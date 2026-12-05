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
pub fn security_headers() -> impl Fn(Request, Handler) -> BoxFuture<Response> + Send + Sync {
    |req: Request, next: Handler| -> BoxFuture<Response> {
        Box::pin(async move {
            let mut resp = next(req).await;
            resp.headers.set("x-content-type-options", "nosniff");
            resp.headers.set("x-frame-options", "DENY");
            resp.headers.set(
                "content-security-policy",
                "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
                 form-action 'self'; frame-ancestors 'none'; base-uri 'self'",
            );
            resp.headers.set("referrer-policy", "same-origin");
            resp
        })
    }
}
