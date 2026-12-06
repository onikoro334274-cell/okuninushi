//! Built-in middleware: access logging and baseline security headers.

use crate::router::{BoxFuture, Handler, Request, Response};

/// Log one line per request to stdout:
/// `127.0.0.1 "GET /path" 200`
pub fn access_log() -> impl Fn(Request, Handler) -> BoxFuture<Response> + Send + Sync {
    |req: Request, next: Handler| -> BoxFuture<Response> {
        Box::pin(async move {
            let addr = req.remote_addr;
            let method = req.method.clone();
            let path = req.path.clone();
            let resp = next(req).await;
            println!("{addr} \"{method} {path}\" {}", resp.status);
            resp
        })
    }
}

/// Baseline security headers on every response.
///
/// HTML responses additionally get `Cache-Control: no-store`:
/// without it, a browser's back/forward cache can
/// restore an authenticated page after logout even though the
/// session is already gone on the server, making it look as if
/// the user is still signed in. Applying it here — centrally,
/// keyed on the HTML content type — covers every page the
/// application renders (signed-in and anonymous alike; an
/// anonymous page carries no account data, and re-fetching it on
/// Back is harmless), while non-HTML responses keep their own
/// caching behaviour: static assets (CSS/JS) stay cacheable, and
/// API / git / download responses are untouched.
pub fn security_headers() -> impl Fn(Request, Handler) -> BoxFuture<Response> + Send + Sync {
    |req: Request, next: Handler| -> BoxFuture<Response> {
        Box::pin(async move {
            let mut resp = next(req).await;
            resp.headers.set("x-content-type-options", "nosniff");
            resp.headers.set("x-frame-options", "DENY");
            // Do not overwrite a Content-Security-Policy the
            // handler already set: some handlers send a stricter
            // policy than the baseline below (for example the raw
            // file delivery, which uses `default-src 'none';
            // sandbox`), and replacing it here would silently
            // weaken that policy on the wire. Handlers that set
            // no policy keep getting the baseline.
            if !resp.headers.contains("content-security-policy") {
                resp.headers.set(
                    "content-security-policy",
                    "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
                     form-action 'self'; frame-ancestors 'none'; base-uri 'self'",
                );
            }
            resp.headers.set("referrer-policy", "same-origin");
            let is_html = resp
                .headers
                .get("content-type")
                .map(|v| {
                    v.split(';')
                        .next()
                        .map(|t| t.trim().eq_ignore_ascii_case("text/html"))
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if is_html {
                resp.headers.set("cache-control", "no-store");
            }
            resp
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn request() -> Request {
        let mut headers = crate::Headers::new();
        headers.set("host", "example.test");
        Request::new(
            "GET".to_string(),
            "/".to_string(),
            "/".to_string(),
            Vec::new(),
            headers,
            "127.0.0.1:40000".parse().unwrap(),
        )
    }

    #[tokio::test]
    async fn html_responses_get_no_store_but_assets_do_not() {
        let handler: Handler = Arc::new(|req: Request| {
            Box::pin(async move {
                if req.path == "/page" {
                    Response::html("<p>secret page</p>")
                } else {
                    Response::bytes(200, "text/css; charset=utf-8", b"body{}".to_vec())
                }
            })
        });
        let mw = security_headers();
        let mut req = request();
        req.path = "/page".to_string();
        let resp = mw(req, handler.clone()).await;
        assert_eq!(resp.headers.get("cache-control"), Some("no-store"));
        let mut req = request();
        req.path = "/assets/app.css".to_string();
        let resp = mw(req, handler).await;
        assert_eq!(resp.headers.get("cache-control"), None);
    }
}
