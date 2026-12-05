//! kunitokotachi — a small hand-rolled HTTP/1.1 web framework.
//!
//! Built directly on tokio's `TcpListener` (no hyper): request-line and
//! header parsing, keep-alive, Content-Length and chunked bodies, a
//! `:param` path router, cookie/form/query helpers, middleware, and
//! streamed responses. Request bodies can be streamed straight into a
//! subprocess stdin, which is how Okuninushi relays git smart-HTTP traffic
//! without buffering whole pushes in memory.
//!
//! The low-level [`http`] module (head parsing, framing, `ConnReader`)
//! is transport-agnostic and is reused by `ukihashi`.

pub mod http;
pub mod middleware;
pub mod router;
pub mod server;

pub use http::{BodyStream, ConnReader, Framing, Headers};
pub use router::{Handler, Middleware, Request, Response, ResponseBody, RouteOpts, Router};
pub use server::serve;
