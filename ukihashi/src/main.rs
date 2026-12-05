//! ukihashi — a hand-rolled TLS-terminating reverse proxy.
//!
//! TLS itself is provided by rustls (cryptography is never hand-rolled);
//! everything else — HTTP parsing, routing, header rewriting, rate
//! limiting, streaming relay — reuses the in-house `kunitokotachi` HTTP
//! machinery.
//!
//! Usage:
//!   ukihashi --listen 0.0.0.0:443 --cert cert.pem --key key.pem \
//!            --backend 127.0.0.1:3000 \
//!            [--route host=addr] [--route host/prefix=addr] ... \
//!            [--http-listen 0.0.0.0:80] \
//!            [--rate-per-min 600] [--max-body-mb 512]
//!
//! Certificates are plain PEM files; a pair obtained from Let's Encrypt
//! (fullchain.pem / privkey.pem) works as-is.

use kunitokotachi::http::{
    is_hop_by_hop, request_framing, response_framing, BoxRead, ConnReader, Framing, Headers,
};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncWriteExt, WriteHalf};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

// ---------------------------------------------------------------- config

#[derive(Clone)]
struct Route {
    host: String,   // lower-cased, without port
    prefix: String, // path prefix, "" or "/something"
    backend: SocketAddr,
}

struct Config {
    listen: SocketAddr,
    cert_path: String,
    key_path: String,
    backend: SocketAddr,
    routes: Vec<Route>,
    http_listen: Option<SocketAddr>,
    rate_per_min: u32,
    max_body: u64,
}

fn parse_args() -> Result<Config, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut listen = None;
    let mut cert = None;
    let mut key = None;
    let mut backend = None;
    let mut routes = Vec::new();
    let mut http_listen = None;
    let mut rate_per_min = 600u32;
    let mut max_body_mb = 512u64;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let value = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("missing value for {arg}"))
        };
        match arg {
            "--listen" => listen = Some(value(&mut i)?),
            "--cert" => cert = Some(value(&mut i)?),
            "--key" => key = Some(value(&mut i)?),
            "--backend" => backend = Some(value(&mut i)?),
            "--http-listen" => http_listen = Some(value(&mut i)?),
            "--route" => {
                let v = value(&mut i)?;
                let (lhs, rhs) = v
                    .split_once('=')
                    .ok_or_else(|| format!("--route expects host[/prefix]=addr, got '{v}'"))?;
                let addr: SocketAddr = rhs
                    .parse()
                    .map_err(|e| format!("--route backend '{rhs}': {e}"))?;
                let (host, prefix) = match lhs.split_once('/') {
                    Some((h, p)) => (h.to_string(), format!("/{p}")),
                    None => (lhs.to_string(), String::new()),
                };
                routes.push(Route {
                    host: host.to_ascii_lowercase(),
                    prefix,
                    backend: addr,
                });
            }
            "--rate-per-min" => {
                rate_per_min = value(&mut i)?.parse().map_err(|e| format!("--rate-per-min: {e}"))?
            }
            "--max-body-mb" => {
                max_body_mb = value(&mut i)?.parse().map_err(|e| format!("--max-body-mb: {e}"))?
            }
            "--help" | "-h" => {
                println!(
                    "usage: ukihashi --listen ADDR --cert FILE --key FILE --backend ADDR \
                     [--route host[/prefix]=ADDR]... [--http-listen ADDR] \
                     [--rate-per-min N] [--max-body-mb N]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    let parse_addr = |v: Option<String>, what: &str| -> Result<SocketAddr, String> {
        v.ok_or_else(|| format!("{what} is required"))?
            .parse()
            .map_err(|e| format!("{what}: {e}"))
    };
    Ok(Config {
        listen: parse_addr(listen, "--listen")?,
        cert_path: cert.ok_or_else(|| "--cert is required".to_string())?,
        key_path: key.ok_or_else(|| "--key is required".to_string())?,
        backend: parse_addr(backend, "--backend")?,
        routes,
        http_listen: match http_listen {
            Some(v) => Some(v.parse().map_err(|e| format!("--http-listen: {e}"))?),
            None => None,
        },
        rate_per_min,
        max_body: max_body_mb * 1024 * 1024,
    })
}

impl Config {
    fn pick_backend(&self, host: &str, path: &str) -> SocketAddr {
        let host = host.to_ascii_lowercase();
        let host = host.split(':').next().unwrap_or("");
        let mut best: Option<&Route> = None;
        for route in &self.routes {
            if route.host != host {
                continue;
            }
            if !route.prefix.is_empty() && !path.starts_with(&route.prefix) {
                continue;
            }
            let better = match best {
                None => true,
                Some(cur) => route.prefix.len() > cur.prefix.len(),
            };
            if better {
                best = Some(route);
            }
        }
        best.map(|r| r.backend).unwrap_or(self.backend)
    }
}

// ---------------------------------------------------------------- rate limiter

/// Fixed-window per-IP request limiter.
struct RateLimiter {
    windows: Mutex<HashMap<IpAddr, (Instant, u32)>>,
    limit: u32,
}

impl RateLimiter {
    fn new(limit: u32) -> RateLimiter {
        RateLimiter {
            windows: Mutex::new(HashMap::new()),
            limit,
        }
    }

    fn allow(&self, ip: IpAddr) -> bool {
        if self.limit == 0 {
            return true;
        }
        let mut map = self.windows.lock().unwrap();
        let entry = map.entry(ip).or_insert_with(|| (Instant::now(), 0));
        if entry.0.elapsed() >= Duration::from_secs(60) {
            *entry = (Instant::now(), 0);
        }
        entry.1 += 1;
        entry.1 <= self.limit
    }
}

// ---------------------------------------------------------------- TLS

fn load_tls_config(cert_path: &str, key_path: &str) -> Result<ServerConfig, String> {
    let cert_data = std::fs::read(cert_path).map_err(|e| format!("read cert {cert_path}: {e}"))?;
    let key_data = std::fs::read(key_path).map_err(|e| format!("read key {key_path}: {e}"))?;
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(&cert_data)
            .collect::<Result<_, _>>()
            .map_err(|e| format!("parse cert PEM: {e}"))?;
    if certs.is_empty() {
        return Err("no certificates found in cert PEM".to_string());
    }
    let key: PrivateKeyDer<'static> =
        PrivateKeyDer::from_pem_slice(&key_data).map_err(|e| format!("parse key PEM: {e}"))?;
    ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS config: {e}"))
}

// ---------------------------------------------------------------- helpers

fn security_headers_missing(headers: &Headers) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    if !headers.contains("strict-transport-security") {
        out.push(("strict-transport-security", "max-age=31536000"));
    }
    if !headers.contains("x-content-type-options") {
        out.push(("x-content-type-options", "nosniff"));
    }
    if !headers.contains("x-frame-options") {
        out.push(("x-frame-options", "DENY"));
    }
    if !headers.contains("referrer-policy") {
        out.push(("referrer-policy", "same-origin"));
    }
    out
}

async fn write_simple<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    status: u16,
    reason: &str,
    body: &str,
    extra: &[(&str, &str)],
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\n",
        body.len()
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes()).await?;
    w.write_all(body.as_bytes()).await?;
    w.flush().await
}

// ---------------------------------------------------------------- proxy core

type ClientReader = ConnReader<BoxRead>;

// ---------------------------------------------------------------- backend pool

/// Maximum idle backend connections kept per backend address.
const MAX_IDLE_PER_BACKEND: usize = 8;

/// How long a pooled backend connection may sit idle before it is
/// discarded on checkout. Well below the backend's 120 s head-read
/// timeout, so a pooled connection is unlikely to have been closed by
/// the backend while it sat in the pool; the stale-connection handling
/// in `handle_one_request` covers the remaining race.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// One reusable backend connection. The reader and the write half are
/// kept as a pair: `ConnReader` buffers bytes it read ahead, so
/// recreating just the reader would silently drop bytes that belong
/// to the next response.
struct BackendConn {
    reader: ConnReader<BoxRead>,
    writer: OwnedWriteHalf,
}

fn header_has_token(headers: &Headers, name: &str, token: &str) -> bool {
    headers
        .get(name)
        .map(|v| {
            v.to_ascii_lowercase()
                .split(',')
                .any(|t| t.trim() == token)
        })
        .unwrap_or(false)
}

/// Methods that may be replayed verbatim on a fresh connection when a
/// pooled connection turned out to be stale. Restricted to the
/// bodyless idempotent methods (RFC 9110 section 9.2.2): replaying is
/// only attempted when the request had no body to re-send, so the
/// replay is always exact.
fn is_idempotent(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "OPTIONS" | "TRACE")
}

/// Outcome of one attempt to forward a request to the backend.
enum AttemptOutcome {
    /// Response fully relayed; the bool is the client keep-alive flag.
    Success(bool),
    /// A fresh connection to the backend could not be established.
    ConnectFailed,
    /// The attempt failed before any byte of the response head was
    /// read, and nothing has been written to the client yet, so the
    /// caller may still answer 502 (or retry, see below).
    /// `may_retry` is true only when replaying the request is exact:
    /// the failure happened before the request body was consumed, or
    /// the request had no body, and no response byte was read.
    BeforeResponse { from_pool: bool, may_retry: bool },
    /// The attempt failed after bytes were exchanged with the client;
    /// nothing more can be sent on this client connection.
    Terminal,
}

struct Proxy {
    config: Arc<Config>,
    limiter: Arc<RateLimiter>,
    /// Idle keep-alive connections to backends, per backend address.
    pool: tokio::sync::Mutex<HashMap<SocketAddr, Vec<(Instant, BackendConn)>>>,
}

impl Proxy {
    /// Take an idle connection to `backend_addr` out of the pool,
    /// discarding any whose idle deadline has passed (dropping them
    /// closes the connection).
    async fn take_pooled(&self, backend_addr: SocketAddr) -> Option<BackendConn> {
        let mut pool = self.pool.lock().await;
        let conns = pool.get_mut(&backend_addr)?;
        while let Some((since, conn)) = conns.pop() {
            if since.elapsed() < IDLE_TIMEOUT {
                return Some(conn);
            }
        }
        None
    }

    /// Return a connection to the pool, unless the per-backend cap is
    /// already reached (then it is dropped, closing it).
    async fn put_pooled(&self, backend_addr: SocketAddr, conn: BackendConn) {
        let mut pool = self.pool.lock().await;
        let conns = pool.entry(backend_addr).or_default();
        if conns.len() < MAX_IDLE_PER_BACKEND {
            conns.push((Instant::now(), conn));
        }
    }

    async fn handle_https_conn(&self, stream: tokio_rustls::server::TlsStream<TcpStream>, addr: SocketAddr) {
        let (rd, mut wr) = tokio::io::split(stream);
        let boxed: BoxRead = Box::new(rd);
        let mut reader: ClientReader = ConnReader::new(boxed);
        loop {
            let keep = self.handle_one_request(&mut reader, &mut wr, addr).await;
            if !keep {
                return;
            }
        }
    }

    /// Returns true if the connection may be reused for another request.
    async fn handle_one_request(
        &self,
        reader: &mut ClientReader,
        wr: &mut WriteHalf<tokio_rustls::server::TlsStream<TcpStream>>,
        addr: SocketAddr,
    ) -> bool {
        let head = match reader.read_head().await {
            Ok(Some(h)) => h,
            _ => return false,
        };
        let (method, target, version) = match head.request_parts() {
            Ok((m, t, v)) => (m.to_string(), t.to_string(), v.to_string()),
            Err(_) => {
                let _ = write_simple(wr, 400, "Bad Request", "bad request\n", &[]).await;
                return false;
            }
        };
        let client_ip = addr.ip();
        if !self.limiter.allow(client_ip) {
            let _ = write_simple(
                wr,
                429,
                "Too Many Requests",
                "rate limit exceeded\n",
                &[("retry-after", "60")],
            )
            .await;
            return false;
        }
        let headers = head.headers.clone();
        let framing = request_framing(&headers);
        if let Framing::Length(n) = framing {
            if n > self.config.max_body {
                let _ = write_simple(wr, 413, "Payload Too Large", "request body too large\n", &[]).await;
                return false;
            }
        }
        let host = headers.get("host").unwrap_or("").to_string();
        let raw_path = target.split('?').next().unwrap_or("/").to_string();
        let backend_addr = self.config.pick_backend(&host, &raw_path);
        let client_close = version == "HTTP/1.0" || header_has_token(&headers, "connection", "close");

        // Forward the request, reusing a pooled backend connection when
        // one is available. If the pooled connection turned out to be
        // stale (the backend closed it while it sat idle) and the
        // request is idempotent and was not read at all by the backend,
        // retry exactly once on a fresh connection. Non-idempotent
        // requests are never replayed: they get a 502 and the client
        // decides whether to run them again.
        let mut attempt = 0;
        loop {
            let pooled = if attempt == 0 {
                self.take_pooled(backend_addr).await
            } else {
                None
            };
            match self
                .forward_once(
                    reader,
                    wr,
                    &method,
                    &target,
                    &headers,
                    framing,
                    &host,
                    client_ip,
                    client_close,
                    backend_addr,
                    pooled,
                )
                .await
            {
                AttemptOutcome::Success(keep) => return keep,
                AttemptOutcome::ConnectFailed | AttemptOutcome::Terminal => return false,
                AttemptOutcome::BeforeResponse { from_pool, may_retry } => {
                    if from_pool && may_retry && is_idempotent(&method) && attempt == 0 {
                        attempt += 1;
                        continue;
                    }
                    let _ = write_simple(wr, 502, "Bad Gateway", "bad gateway\n", &[]).await;
                    return false;
                }
            }
        }
    }

    /// One forwarding attempt. Uses `pooled` when given, otherwise
    /// opens a fresh connection to `backend_addr`. On success the
    /// backend connection is returned to the pool if it is safe to
    /// reuse (see the conditions at the end).
    #[allow(clippy::too_many_arguments)]
    async fn forward_once(
        &self,
        reader: &mut ClientReader,
        wr: &mut WriteHalf<tokio_rustls::server::TlsStream<TcpStream>>,
        method: &str,
        target: &str,
        headers: &Headers,
        framing: Framing,
        host: &str,
        client_ip: IpAddr,
        client_close: bool,
        backend_addr: SocketAddr,
        pooled: Option<BackendConn>,
    ) -> AttemptOutcome {
        let from_pool = pooled.is_some();
        let conn = match pooled {
            Some(c) => c,
            None => {
                let stream = match TcpStream::connect(backend_addr).await {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("ukihashi: backend {backend_addr} connect failed: {e}");
                        let _ = write_simple(wr, 502, "Bad Gateway", "bad gateway\n", &[]).await;
                        return AttemptOutcome::ConnectFailed;
                    }
                };
                let _ = stream.set_nodelay(true);
                let (brd, bwr) = stream.into_split();
                let bboxed: BoxRead = Box::new(brd);
                BackendConn {
                    reader: ConnReader::new(bboxed),
                    writer: bwr,
                }
            }
        };
        let BackendConn {
            reader: mut breader,
            writer: mut bwr,
        } = conn;

        // Forward the request head. Keep-alive is requested explicitly
        // so the connection can go back into the pool afterwards.
        let mut out = format!("{method} {target} HTTP/1.1\r\n");
        let mut has_host = false;
        for (name, value) in headers.iter() {
            if is_hop_by_hop(name) || name == "content-length" || name == "x-forwarded-for" {
                continue;
            }
            if name == "host" {
                has_host = true;
            }
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        if !has_host {
            out.push_str(&format!("host: {host}\r\n"));
        }
        let prior_xff = headers.get("x-forwarded-for").unwrap_or("");
        let xff = if prior_xff.is_empty() {
            client_ip.to_string()
        } else {
            format!("{prior_xff}, {client_ip}")
        };
        out.push_str(&format!("x-forwarded-for: {xff}\r\n"));
        out.push_str("x-forwarded-proto: https\r\n");
        if !host.is_empty() {
            out.push_str(&format!("x-forwarded-host: {host}\r\n"));
        }
        match framing {
            Framing::Length(n) => out.push_str(&format!("content-length: {n}\r\n")),
            Framing::Chunked => out.push_str("transfer-encoding: chunked\r\n"),
            Framing::Empty | Framing::UntilClose => {}
        }
        out.push_str("connection: keep-alive\r\n\r\n");
        if bwr.write_all(out.as_bytes()).await.is_err() {
            // Nothing of the request body has been consumed yet, so the
            // request can still be replayed exactly.
            return AttemptOutcome::BeforeResponse {
                from_pool,
                may_retry: true,
            };
        }

        // Forward the request body.
        let body_result = match framing {
            Framing::Empty | Framing::UntilClose => Ok(0),
            Framing::Length(n) => reader.copy_n(&mut bwr, n).await,
            Framing::Chunked => reader.copy_chunked_relay(&mut bwr).await,
        };
        if body_result.is_err() {
            return AttemptOutcome::BeforeResponse {
                from_pool,
                // A body may have been partly consumed from the client;
                // only a bodyless request can be replayed exactly.
                may_retry: matches!(framing, Framing::Empty),
            };
        }
        if bwr.flush().await.is_err() {
            return AttemptOutcome::BeforeResponse {
                from_pool,
                may_retry: matches!(framing, Framing::Empty),
            };
        }

        // Read and forward the response head. Ok(None) from read_head
        // is a clean EOF before a single byte: the classic stale
        // pooled connection. Any Err may mean a partial head was read,
        // which must not be treated as "nothing was read".
        let resp_head = match breader.read_head().await {
            Ok(Some(h)) => h,
            Ok(None) => {
                return AttemptOutcome::BeforeResponse {
                    from_pool,
                    may_retry: matches!(framing, Framing::Empty),
                }
            }
            Err(_) => {
                return AttemptOutcome::BeforeResponse {
                    from_pool,
                    may_retry: false,
                }
            }
        };
        let (ver, status, reason) = match resp_head.response_parts() {
            Ok(p) => p,
            Err(_) => {
                return AttemptOutcome::BeforeResponse {
                    from_pool,
                    may_retry: false,
                }
            }
        };
        let resp_headers = resp_head.headers.clone();
        let resp_framing = response_framing(method, status, &resp_headers);

        let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
        for (name, value) in resp_headers.iter() {
            if is_hop_by_hop(name) || name == "content-length" {
                continue;
            }
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        for (k, v) in security_headers_missing(&resp_headers) {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        match resp_framing {
            Framing::Length(n) => out.push_str(&format!("content-length: {n}\r\n")),
            Framing::Chunked => out.push_str("transfer-encoding: chunked\r\n"),
            Framing::UntilClose => out.push_str("transfer-encoding: chunked\r\n"),
            Framing::Empty => out.push_str("content-length: 0\r\n"),
        }
        if client_close {
            out.push_str("connection: close\r\n");
        }
        out.push_str("\r\n");
        if wr.write_all(out.as_bytes()).await.is_err() {
            return AttemptOutcome::Terminal;
        }

        // Forward the response body.
        let sent = match resp_framing {
            Framing::Empty => Ok(0),
            Framing::Length(n) => breader.copy_n(wr, n).await,
            Framing::Chunked => breader.copy_chunked_relay(wr).await,
            Framing::UntilClose => breader.copy_encode_chunked(wr).await,
        };
        let sent = match sent {
            Ok(n) => n,
            // Truncated or failed transfer: neither connection is in a
            // known-good state, so neither is reused.
            Err(_) => return AttemptOutcome::Terminal,
        };
        if wr.flush().await.is_err() {
            return AttemptOutcome::Terminal;
        }
        println!(
            "{} \"{method} {target}\" {status} {sent}",
            client_ip
        );

        // Return the backend connection to the pool only when the next
        // response on it is guaranteed to start at a clean boundary:
        // the body framing was self-delimiting (not until-close), the
        // backend did not announce a close (an HTTP/1.0 response
        // without an explicit keep-alive counts as a close), no bytes
        // were read ahead past this response, and the transfer above
        // completed without error.
        let resp_close = header_has_token(&resp_headers, "connection", "close")
            || (ver == "HTTP/1.0" && !header_has_token(&resp_headers, "connection", "keep-alive"));
        let reusable = resp_framing != Framing::UntilClose
            && !resp_close
            && breader.buffered().is_empty();
        if reusable {
            self.put_pooled(
                backend_addr,
                BackendConn {
                    reader: breader,
                    writer: bwr,
                },
            )
            .await;
        }
        AttemptOutcome::Success(!client_close)
    }
}

// ---------------------------------------------------------------- HTTP redirect listener

async fn handle_http_conn(stream: TcpStream, _addr: SocketAddr, https_port: u16) {
    let (rd, mut wr) = stream.into_split();
    let boxed: BoxRead = Box::new(rd);
    let mut reader: ConnReader<BoxRead> = ConnReader::new(boxed);
    let head = match reader.read_head().await {
        Ok(Some(h)) => h,
        _ => return,
    };
    let Ok((_, target, _)) = head.request_parts() else {
        return;
    };
    // Rebuild the authority for the HTTPS side: keep the host name, drop
    // the HTTP port, and add the HTTPS port when it is not 443.
    let host = head.headers.get("host").unwrap_or("");
    let host_name = host.split(':').next().unwrap_or("");
    let authority = if https_port == 443 {
        host_name.to_string()
    } else {
        format!("{host_name}:{https_port}")
    };
    let location = format!("https://{authority}{target}");
    let _ = write_simple(
        &mut wr,
        301,
        "Moved Permanently",
        "moved permanently\n",
        &[("location", &location)],
    )
    .await;
}

// ---------------------------------------------------------------- main

#[tokio::main]
async fn main() {
    let config = match parse_args() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("ukihashi: {e}");
            std::process::exit(2);
        }
    };
    // rustls needs an explicit crypto provider when built without the
    // default aws-lc-rs backend.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let tls_config = match load_tls_config(&config.cert_path, &config.key_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ukihashi: {e}");
            std::process::exit(1);
        }
    };
    let acceptor = TlsAcceptor::from(Arc::new(tls_config));
    let proxy = Arc::new(Proxy {
        limiter: Arc::new(RateLimiter::new(config.rate_per_min)),
        config: config.clone(),
        pool: tokio::sync::Mutex::new(HashMap::new()),
    });

    if let Some(http_addr) = config.http_listen {
        let https_port = config.listen.port();
        tokio::spawn(async move {
            match TcpListener::bind(http_addr).await {
                Ok(listener) => {
                    println!("ukihashi: redirect listener on http://{http_addr}");
                    loop {
                        match listener.accept().await {
                            Ok((stream, addr)) => {
                                tokio::spawn(handle_http_conn(stream, addr, https_port));
                            }
                            Err(e) => eprintln!("ukihashi: http accept failed: {e}"),
                        }
                    }
                }
                Err(e) => eprintln!("ukihashi: cannot bind {http_addr}: {e}"),
            }
        });
    }

    let listener = match TcpListener::bind(config.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ukihashi: cannot bind {}: {e}", config.listen);
            std::process::exit(1);
        }
    };
    println!(
        "ukihashi: listening on https://{} (default backend {})",
        config.listen, config.backend
    );
    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("ukihashi: accept failed: {e}");
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let proxy = proxy.clone();
        tokio::spawn(async move {
            match acceptor.accept(stream).await {
                Ok(tls) => proxy.handle_https_conn(tls, addr).await,
                Err(e) => eprintln!("ukihashi: TLS handshake with {addr} failed: {e}"),
            }
        });
    }
}
