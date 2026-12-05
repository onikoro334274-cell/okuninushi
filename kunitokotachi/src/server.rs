//! The HTTP/1.1 server: accepts TCP connections, parses requests with
//! keep-alive, routes them, and writes responses (buffered bodies with a
//! Content-Length, streamed bodies chunked).

use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::http::{parse_pairs, percent_decode, request_framing, BoxRead, ConnReader};
use crate::router::{reason_phrase, Request, Response, ResponseBody, Router};

const HEAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Run the server forever on an already-bound listener.
pub async fn serve(listener: TcpListener, router: Router) -> io::Result<()> {
    loop {
        let (stream, addr) = listener.accept().await?;
        let router = router.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_conn(stream, addr, router).await {
                // Routine client disconnects are not log-worthy noise at
                // debug level; keep it to one line on stderr.
                eprintln!("kunitokotachi: connection from {addr} ended with error: {e}");
            }
        });
    }
}

async fn handle_conn(stream: TcpStream, addr: SocketAddr, router: Router) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let (rd, mut wr) = stream.into_split();
    let boxed: BoxRead = Box::new(rd);
    let mut reader: Option<ConnReader<BoxRead>> = Some(ConnReader::new(boxed));

    loop {
        let head = {
            let r = reader.as_mut().expect("reader present");
            match tokio::time::timeout(HEAD_TIMEOUT, r.read_head()).await {
                Ok(Ok(Some(head))) => head,
                // Clean EOF, timeout or malformed head: close quietly.
                _ => return Ok(()),
            }
        };
        let (method, target, version) = match head.request_parts() {
            Ok(parts) => {
                let (m, t, v) = parts;
                (m.to_string(), t.to_string(), v.to_string())
            }
            Err(_) => {
                let resp = Response::text(400, "bad request\n");
                write_response_owned(&mut wr, resp, "GET", true).await?;
                return Ok(());
            }
        };
        let headers = head.headers.clone();
        let (raw_path, raw_query) = match target.split_once('?') {
            Some((p, q)) => (p, q),
            None => (target.as_str(), ""),
        };
        let path = percent_decode(raw_path);
        let query = parse_pairs(raw_query);
        let framing = request_framing(&headers);
        let mut close_after = !keep_alive(&version, headers.get("connection"));

        let matched = router.match_route(&method, &path);
        let (handler, opts, params) = match &matched {
            Some((h, o, p)) => (Some(h.clone()), *o, p.clone()),
            None => (None, Default::default(), Default::default()),
        };

        let mut req = Request::new(
            method.clone(),
            path,
            target,
            query,
            headers.clone(),
            addr,
        );
        req.params = params;

        if let Some(opts) = opts.streaming_body.then_some(opts) {
            // Streaming route: hand the live body stream to the handler.
            // The connection is closed afterwards (documented
            // simplification; git clients open a connection per RPC).
            let r = reader.take().expect("reader present");
            let stream = r.body_stream(framing, Some(opts.body_limit));
            req.set_stream(stream);
            close_after = true;
        } else {
            let limit = opts.body_limit;
            let r = reader.as_mut().expect("reader present");
            match r.read_body(framing, limit).await {
                Ok(bytes) => req.set_buffered(bytes),
                Err(e) => {
                    if e.to_string().contains("too large") {
                        let resp = Response::text(413, "request body too large\n");
                        let _ = write_response_owned(&mut wr, resp, &method, true).await;
                    }
                    return Ok(());
                }
            }
        }

        let handler = handler.unwrap_or_else(|| router.fallback_handler());
        let resp = router.dispatch(req, handler).await;
        write_response_owned(&mut wr, resp, &method, close_after).await?;
        if close_after {
            return Ok(());
        }
    }
}

fn keep_alive(version: &str, connection: Option<&str>) -> bool {
    let conn = connection.unwrap_or("").to_ascii_lowercase();
    if conn.split(',').any(|t| t.trim() == "close") {
        return false;
    }
    if version == "HTTP/1.0" {
        return conn.split(',').any(|t| t.trim() == "keep-alive");
    }
    true
}

/// Serialize one response (taking ownership so streamed bodies can be
/// pumped). HEAD requests suppress the body; `close` adds a
/// `Connection: close` header.
async fn write_response_owned<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    resp: Response,
    method: &str,
    close: bool,
) -> io::Result<()> {
    let Response {
        status,
        mut headers,
        body,
    } = resp;
    match &body {
        ResponseBody::Empty => {
            if !headers.contains("content-length") {
                headers.set("content-length", "0");
            }
        }
        ResponseBody::Bytes(bytes) => {
            if !headers.contains("content-length") {
                headers.set("content-length", &bytes.len().to_string());
            }
        }
        ResponseBody::Stream(_, len) => match len {
            Some(n) => {
                if !headers.contains("content-length") {
                    headers.set("content-length", &n.to_string());
                }
            }
            None => {
                headers.remove("content-length");
                headers.set("transfer-encoding", "chunked");
            }
        },
    }
    if close {
        headers.set("connection", "close");
    }
    let mut head = format!("HTTP/1.1 {} {}\r\n", status, reason_phrase(status));
    for (name, value) in headers.iter() {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes()).await?;
    if method != "HEAD" {
        match body {
            ResponseBody::Empty => {}
            ResponseBody::Bytes(bytes) => {
                w.write_all(&bytes).await?;
            }
            ResponseBody::Stream(stream, len) => {
                let mut stream = stream;
                write_stream_body(w, &mut stream, len).await?;
            }
        }
    }
    w.flush().await
}

async fn write_stream_body<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    stream: &mut (dyn AsyncRead + Send + Unpin),
    len: Option<u64>,
) -> io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 16 * 1024];
    match len {
        Some(total) => {
            let mut remaining = total;
            while remaining > 0 {
                let want = (buf.len() as u64).min(remaining) as usize;
                let n = stream.read(&mut buf[..want]).await?;
                if n == 0 {
                    break;
                }
                w.write_all(&buf[..n]).await?;
                remaining -= n as u64;
            }
        }
        None => {
            loop {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                w.write_all(format!("{:x}\r\n", n).as_bytes()).await?;
                w.write_all(&buf[..n]).await?;
                w.write_all(b"\r\n").await?;
            }
            w.write_all(b"0\r\n\r\n").await?;
        }
    }
    Ok(())
}
