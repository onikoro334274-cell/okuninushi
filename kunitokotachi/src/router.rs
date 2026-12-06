//! Request / Response types, the path router and the middleware chain.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::AsyncRead;

use crate::http::{parse_pairs, BodyStream, Headers};

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// A route handler: takes ownership of the request, returns a response.
pub type Handler = Arc<dyn Fn(Request) -> BoxFuture<Response> + Send + Sync>;

/// Middleware wraps the rest of the chain (`next`).
pub type Middleware = Arc<dyn Fn(Request, Handler) -> BoxFuture<Response> + Send + Sync>;

// ---------------------------------------------------------------- Request

enum RequestBody {
    Buffered(Vec<u8>),
    Stream(BodyStream),
    Empty,
}

/// One HTTP request as seen by handlers.
pub struct Request {
    pub method: String,
    /// Percent-decoded path (no query string).
    pub path: String,
    /// Raw request target as sent by the client.
    pub target: String,
    pub query: Vec<(String, String)>,
    pub headers: Headers,
    /// Path parameters captured by the router (`:name` segments).
    pub params: HashMap<String, String>,
    pub remote_addr: SocketAddr,
    body: RequestBody,
}

impl Request {
    pub(crate) fn new(
        method: String,
        path: String,
        target: String,
        query: Vec<(String, String)>,
        headers: Headers,
        remote_addr: SocketAddr,
    ) -> Request {
        Request {
            method,
            path,
            target,
            query,
            headers,
            params: HashMap::new(),
            remote_addr,
            body: RequestBody::Empty,
        }
    }

    pub(crate) fn set_buffered(&mut self, bytes: Vec<u8>) {
        self.body = RequestBody::Buffered(bytes);
    }

    pub(crate) fn set_stream(&mut self, stream: BodyStream) {
        self.body = RequestBody::Stream(stream);
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params.get(name).map(|s| s.as_str())
    }

    pub fn query_get(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// All values of a repeated query parameter, in order
    /// (`?status=1&status=3` yields both). Empty when absent.
    pub fn query_all(&self, name: &str) -> Vec<&str> {
        self.query
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        let raw = self.headers.get("cookie")?;
        for part in raw.split(';') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                if k == name {
                    return Some(v.to_string());
                }
            }
        }
        None
    }

    /// Buffered body bytes (empty for streaming requests).
    pub fn body(&self) -> &[u8] {
        match &self.body {
            RequestBody::Buffered(b) => b,
            _ => &[],
        }
    }

    /// Parse the buffered body as application/x-www-form-urlencoded.
    pub fn form(&self) -> HashMap<String, String> {
        crate::http::pairs_to_map(&parse_pairs(&String::from_utf8_lossy(self.body())))
    }

    /// All values of a repeated form field, in order. Unlike
    /// `form`, which keeps only the first value per name, this
    /// preserves every occurrence (e.g. one hidden field per
    /// selected value of a multi-valued filter).
    pub fn form_all(&self, name: &str) -> Vec<String> {
        parse_pairs(&String::from_utf8_lossy(self.body()))
            .into_iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v)
            .collect()
    }

    /// Take the streaming body (only for routes declared streaming).
    /// Returns None if the body was buffered or already taken.
    pub fn take_body_stream(&mut self) -> Option<BodyStream> {
        match std::mem::replace(&mut self.body, RequestBody::Empty) {
            RequestBody::Stream(s) => Some(s),
            other => {
                self.body = other;
                None
            }
        }
    }
}

// ---------------------------------------------------------------- Response

pub enum ResponseBody {
    Empty,
    Bytes(Vec<u8>),
    /// Streamed body; `Some(n)` = known length, `None` = chunked encoding.
    Stream(Box<dyn AsyncRead + Send + Unpin>, Option<u64>),
}

pub struct Response {
    pub status: u16,
    pub headers: Headers,
    pub body: ResponseBody,
}

impl Response {
    pub fn new(status: u16) -> Response {
        Response {
            status,
            headers: Headers::new(),
            body: ResponseBody::Empty,
        }
    }

    pub fn html(body: impl Into<String>) -> Response {
        let mut resp = Response::new(200);
        resp.headers
            .set("content-type", "text/html; charset=utf-8");
        resp.body = ResponseBody::Bytes(body.into().into_bytes());
        resp
    }

    pub fn text(status: u16, body: impl Into<String>) -> Response {
        let mut resp = Response::new(status);
        resp.headers
            .set("content-type", "text/plain; charset=utf-8");
        resp.body = ResponseBody::Bytes(body.into().into_bytes());
        resp
    }

    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Response {
        let mut resp = Response::new(status);
        resp.headers.set("content-type", content_type);
        resp.body = ResponseBody::Bytes(body);
        resp
    }

    /// 303 See Other redirect (post/redirect/get for HTML forms).
    pub fn redirect(location: &str) -> Response {
        let mut resp = Response::new(303);
        resp.headers.set("location", location);
        resp
    }

    pub fn stream<S>(stream: S, len: Option<u64>) -> Response
    where
        S: AsyncRead + Send + Unpin + 'static,
    {
        Response {
            status: 200,
            headers: Headers::new(),
            body: ResponseBody::Stream(Box::new(stream), len),
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Response {
        self.headers.set(name, value);
        self
    }

    pub fn append_header(mut self, name: &str, value: &str) -> Response {
        self.headers.append(name, value);
        self
    }
}

pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

// ---------------------------------------------------------------- Router

#[derive(Debug, Clone, Copy)]
pub struct RouteOpts {
    /// Max buffered body size (bytes). Streaming routes use it as the
    /// stream limit instead.
    pub body_limit: u64,
    /// If true, the handler receives the body as a `BodyStream` and the
    /// connection is closed after the response (used for git transport).
    pub streaming_body: bool,
}

impl Default for RouteOpts {
    fn default() -> Self {
        RouteOpts {
            body_limit: 2 * 1024 * 1024,
            streaming_body: false,
        }
    }
}

enum Segment {
    Literal(String),
    Param(String),
}

struct Route {
    method: String,
    segments: Vec<Segment>,
    literal_count: usize,
    handler: Handler,
    opts: RouteOpts,
}

struct RouterInner {
    routes: Vec<Route>,
    middlewares: Vec<Middleware>,
    fallback: Handler,
}

#[derive(Clone)]
pub struct Router {
    inner: Arc<RouterInner>,
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

impl Router {
    pub fn new() -> Router {
        Router {
            inner: Arc::new(RouterInner {
                routes: Vec::new(),
                middlewares: Vec::new(),
                fallback: Arc::new(|_req| {
                    Box::pin(async { Response::text(404, "not found\n") })
                }),
            }),
        }
    }

    fn with_inner(&self, f: impl FnOnce(&mut RouterInner)) -> Router {
        let mut inner = (*self.inner).clone_inner();
        f(&mut inner);
        Router {
            inner: Arc::new(inner),
        }
    }

    pub fn route<F, Fut>(self, method: &str, pattern: &str, opts: RouteOpts, f: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let handler: Handler = Arc::new(move |req| Box::pin(f(req)));
        self.with_inner(|inner| {
            inner.routes.push(Route {
                method: method.to_string(),
                segments: parse_pattern(pattern),
                literal_count: parse_pattern(pattern)
                    .iter()
                    .filter(|s| matches!(s, Segment::Literal(_)))
                    .count(),
                handler,
                opts,
            });
        })
    }

    pub fn get<F, Fut>(self, pattern: &str, f: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.route("GET", pattern, RouteOpts::default(), f)
    }

    pub fn post<F, Fut>(self, pattern: &str, f: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.route("POST", pattern, RouteOpts::default(), f)
    }

    pub fn middleware<F, Fut>(self, f: F) -> Router
    where
        F: Fn(Request, Handler) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let mw: Middleware = Arc::new(move |req, next| Box::pin(f(req, next)));
        self.with_inner(|inner| inner.middlewares.push(mw))
    }

    pub fn fallback<F, Fut>(self, f: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let handler: Handler = Arc::new(move |req| Box::pin(f(req)));
        self.with_inner(|inner| inner.fallback = handler)
    }

    /// Find the best route for (method, path). Among all pattern matches
    /// the one with the most literal segments wins; ties keep the
    /// earliest registration.
    pub(crate) fn match_route(
        &self,
        method: &str,
        path: &str,
    ) -> Option<(Handler, RouteOpts, HashMap<String, String>)> {
        let path_segments: Vec<&str> = split_path(path);
        let mut best: Option<(&Route, HashMap<String, String>)> = None;
        for route in &self.inner.routes {
            if route.method != method {
                continue;
            }
            if let Some(params) = match_segments(&route.segments, &path_segments) {
                let better = match &best {
                    None => true,
                    Some((cur, _)) => route.literal_count > cur.literal_count,
                };
                if better {
                    best = Some((route, params));
                }
            }
        }
        best.map(|(route, params)| (route.handler.clone(), route.opts, params))
    }

    pub(crate) fn fallback_handler(&self) -> Handler {
        self.inner.fallback.clone()
    }

    /// Run the middleware chain around the final handler.
    pub(crate) async fn dispatch(&self, req: Request, handler: Handler) -> Response {
        let mut next = handler;
        for mw in self.inner.middlewares.iter().rev() {
            let mw = mw.clone();
            let inner_next = next;
            next = Arc::new(move |req| {
                let inner_next = inner_next.clone();
                mw(req, inner_next)
            });
        }
        next(req).await
    }
}

impl RouterInner {
    fn clone_inner(&self) -> RouterInner {
        RouterInner {
            routes: self
                .routes
                .iter()
                .map(|r| Route {
                    method: r.method.clone(),
                    segments: r
                        .segments
                        .iter()
                        .map(|s| match s {
                            Segment::Literal(v) => Segment::Literal(v.clone()),
                            Segment::Param(v) => Segment::Param(v.clone()),
                        })
                        .collect(),
                    literal_count: r.literal_count,
                    handler: r.handler.clone(),
                    opts: r.opts,
                })
                .collect(),
            middlewares: self.middlewares.clone(),
            fallback: self.fallback.clone(),
        }
    }
}

fn parse_pattern(pattern: &str) -> Vec<Segment> {
    split_path(pattern)
        .into_iter()
        .map(|seg| {
            if let Some(name) = seg.strip_prefix(':') {
                Segment::Param(name.to_string())
            } else {
                Segment::Literal(seg.to_string())
            }
        })
        .collect()
}

pub fn split_path(path: &str) -> Vec<&str> {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('/').collect()
    }
}

fn match_segments(pattern: &[Segment], path: &[&str]) -> Option<HashMap<String, String>> {
    if pattern.len() != path.len() {
        return None;
    }
    let mut params = HashMap::new();
    for (seg, actual) in pattern.iter().zip(path.iter()) {
        match seg {
            Segment::Literal(lit) => {
                if lit != actual {
                    return None;
                }
            }
            Segment::Param(name) => {
                params.insert(name.clone(), actual.to_string());
            }
        }
    }
    Some(params)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_handler() -> Handler {
        Arc::new(|_req| Box::pin(async { Response::text(200, "ok") }))
    }

    #[test]
    fn split_path_trims_slashes() {
        assert_eq!(split_path("/"), Vec::<&str>::new());
        assert_eq!(split_path(""), Vec::<&str>::new());
        assert_eq!(split_path("/a/b/"), vec!["a", "b"]);
        assert_eq!(split_path("a/b"), vec!["a", "b"]);
    }

    #[test]
    fn match_segments_captures_params() {
        let pattern = parse_pattern("/:key/issues/:number");
        let params = match_segments(&pattern, &["demo", "issues", "42"]).unwrap();
        assert_eq!(params.get("key").map(|s| s.as_str()), Some("demo"));
        assert_eq!(params.get("number").map(|s| s.as_str()), Some("42"));
        // Literal mismatch and length mismatch do not match.
        assert!(match_segments(&pattern, &["demo", "wiki", "42"]).is_none());
        assert!(match_segments(&pattern, &["demo", "issues"]).is_none());
        assert!(match_segments(&pattern, &["demo", "issues", "42", "x"]).is_none());
    }

    #[test]
    fn match_route_prefers_more_literals() {
        // A literal route registered *after* a param route still wins
        // for its exact path (this is what keeps /:key from swallowing
        // /projects/new and /my/board).
        let router = Router::new()
            .route("GET", "/:key", RouteOpts::default(), |_req| async { Response::text(200, "param") })
            .route("GET", "/projects/new", RouteOpts::default(), |_req| async { Response::text(200, "literal") });
        let (_, _, params) = router.match_route("GET", "/projects/new").unwrap();
        assert!(params.is_empty());
        let (_, _, params) = router.match_route("GET", "/something").unwrap();
        assert_eq!(params.get("key").map(|s| s.as_str()), Some("something"));
    }

    #[test]
    fn match_route_requires_method_and_path() {
        let router = Router::new().route("POST", "/a/:b", RouteOpts::default(), |_req| async {
            Response::text(200, "x")
        });
        assert!(router.match_route("GET", "/a/1").is_none());
        assert!(router.match_route("POST", "/a").is_none());
        assert!(router.match_route("POST", "/a/1").is_some());
    }

    #[test]
    fn request_helpers_read_params_query_cookies() {
        let mut headers = Headers::new();
        headers.append("Cookie", "okuninushi_session=abc123; theme=dark");
        let mut req = Request::new(
            "GET".to_string(),
            "/demo/issues".to_string(),
            "/demo/issues?status=2&q=a+b".to_string(),
            crate::http::parse_pairs("status=2&q=a+b"),
            headers,
            "127.0.0.1:40000".parse().unwrap(),
        );
        req.params
            .insert("key".to_string(), "demo".to_string());
        assert_eq!(req.param("key"), Some("demo"));
        assert_eq!(req.param("missing"), None);
        assert_eq!(req.query_get("status"), Some("2"));
        assert_eq!(req.query_all("status"), vec!["2"]);
        assert_eq!(req.query_all("missing"), Vec::<&str>::new());
        assert_eq!(req.query_get("q"), Some("a b"));
        assert_eq!(req.cookie("okuninushi_session").as_deref(), Some("abc123"));
        assert_eq!(req.cookie("theme").as_deref(), Some("dark"));
        assert_eq!(req.cookie("nope"), None);
    }

    #[test]
    fn repeated_query_and_form_values_are_all_kept() {
        let mut req = Request::new(
            "POST".to_string(),
            "/demo/issues".to_string(),
            "/demo/issues?status=1&status=3&tracker=2".to_string(),
            crate::http::parse_pairs("status=1&status=3&tracker=2"),
            Headers::new(),
            "127.0.0.1:40000".parse().unwrap(),
        );
        // query_get still returns the first value; query_all returns all.
        assert_eq!(req.query_get("status"), Some("1"));
        assert_eq!(req.query_all("status"), vec!["1", "3"]);
        assert_eq!(req.query_all("tracker"), vec!["2"]);
        req.set_buffered(b"status=5&name=x&status=7".to_vec());
        assert_eq!(req.form_all("status"), vec!["5".to_string(), "7".to_string()]);
        assert_eq!(req.form_all("missing"), Vec::<String>::new());
        // The map view keeps its first-value-wins behaviour.
        assert_eq!(req.form().get("status").map(|s| s.as_str()), Some("5"));
    }

    #[test]
    fn response_builders_set_status_and_headers() {
        let r = Response::redirect("/login");
        assert_eq!(r.status, 303);
        assert_eq!(r.headers.get("location"), Some("/login"));
        let r = Response::html("<p>x</p>".to_string()).header("X-Test", "1");
        assert_eq!(r.status, 200);
        assert_eq!(r.headers.get("x-test"), Some("1"));
        let _ = ok_handler(); // keep the helper used
    }
}
