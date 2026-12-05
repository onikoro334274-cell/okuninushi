//! Low-level HTTP/1.1 machinery: header storage, head parsing, a buffered
//! connection reader with body framing (Content-Length / chunked), and a
//! streaming body reader used to pipe request bodies into subprocesses
//! without loading them into memory.
//!
//! This module is deliberately transport-agnostic: `ConnReader` works over
//! any `AsyncRead` (plain TCP, TLS, ...), which lets `ukihashi` reuse the
//! same parsing and framing code as the framework's own server.

use std::collections::HashMap;
use std::future::{poll_fn, Future};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

/// Boxed byte stream used where the concrete transport type must be erased.
pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;

pub const MAX_HEAD_BYTES: usize = 64 * 1024;
const READ_CHUNK: usize = 16 * 1024;

/// How long a ConnReader waits for the next bytes before giving up
/// on the peer (an *idle* gap, not a total deadline — see
/// ConnReader::poll_read_more). Matches the server's head timeout.
pub const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

// ---------------------------------------------------------------- Headers

/// Case-insensitive, order-preserving header collection.
/// Names are stored lower-cased.
#[derive(Debug, Clone, Default)]
pub struct Headers {
    entries: Vec<(String, String)>,
}

impl Headers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.entries
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn get_all(&self, name: &str) -> Vec<&str> {
        let name = name.to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Replace all values for `name` with a single one.
    pub fn set(&mut self, name: &str, value: &str) {
        let name = name.to_ascii_lowercase();
        self.entries.retain(|(k, _)| *k != name);
        self.entries.push((name, value.to_string()));
    }

    pub fn append(&mut self, name: &str, value: &str) {
        self.entries
            .push((name.to_ascii_lowercase(), value.to_string()));
    }

    pub fn remove(&mut self, name: &str) {
        let name = name.to_ascii_lowercase();
        self.entries.retain(|(k, _)| *k != name);
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

// ---------------------------------------------------------------- Head

/// A parsed start-line + headers block (request or response).
#[derive(Debug, Clone)]
pub struct Head {
    pub start_line: String,
    pub headers: Headers,
}

impl Head {
    /// For requests: (method, target, version).
    pub fn request_parts(&self) -> io::Result<(&str, &str, &str)> {
        let mut it = self.start_line.splitn(3, ' ');
        let method = it.next().unwrap_or("");
        let target = it
            .next()
            .ok_or_else(|| err("request line missing target"))?;
        let version = it
            .next()
            .ok_or_else(|| err("request line missing version"))?;
        if method.is_empty() || !version.starts_with("HTTP/") {
            return Err(err("malformed request line"));
        }
        Ok((method, target, version))
    }

    /// For responses: (version, status code, reason).
    pub fn response_parts(&self) -> io::Result<(&str, u16, &str)> {
        let mut it = self.start_line.splitn(3, ' ');
        let version = it.next().unwrap_or("");
        let code = it
            .next()
            .ok_or_else(|| err("status line missing code"))?
            .parse::<u16>()
            .map_err(|_| err("malformed status code"))?;
        let reason = it.next().unwrap_or("");
        Ok((version, code, reason))
    }
}

pub fn err(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

pub fn too_large(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

// ---------------------------------------------------------------- Framing

/// How a message body is delimited on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    Empty,
    Length(u64),
    Chunked,
    /// Read until the peer closes (response bodies without length only).
    UntilClose,
}

fn is_chunked(headers: &Headers) -> bool {
    headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().split(',').any(|t| t.trim() == "chunked"))
        .unwrap_or(false)
}

fn content_length(headers: &Headers) -> Option<u64> {
    headers.get("content-length")?.trim().parse::<u64>().ok()
}

pub fn request_framing(headers: &Headers) -> Framing {
    if is_chunked(headers) {
        Framing::Chunked
    } else if let Some(n) = content_length(headers) {
        if n == 0 {
            Framing::Empty
        } else {
            Framing::Length(n)
        }
    } else {
        Framing::Empty
    }
}

pub fn response_framing(method: &str, status: u16, headers: &Headers) -> Framing {
    if method == "HEAD" || (100..200).contains(&status) || status == 204 || status == 304 {
        return Framing::Empty;
    }
    if is_chunked(headers) {
        Framing::Chunked
    } else if let Some(n) = content_length(headers) {
        Framing::Length(n)
    } else {
        Framing::UntilClose
    }
}

/// Hop-by-hop headers that a proxy must not forward (RFC 9110 §7.6.1),
/// plus Host / framing headers that the proxy sets itself.
pub const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub fn is_hop_by_hop(name: &str) -> bool {
    HOP_BY_HOP.contains(&name.to_ascii_lowercase().as_str())
}

// ---------------------------------------------------------------- ConnReader

/// Buffered reader over a byte stream. Owns bytes that were read ahead
/// (e.g. body bytes that arrived together with the head), so nothing is
/// lost between parsing the head and consuming the body.
pub struct ConnReader<R> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    idle_timeout: Duration,
    idle_sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<R: AsyncRead + Unpin> ConnReader<R> {
    pub fn new(inner: R) -> Self {
        Self::with_idle_timeout(inner, READ_IDLE_TIMEOUT)
    }

    pub fn with_idle_timeout(inner: R, idle_timeout: Duration) -> Self {
        ConnReader {
            inner,
            buf: Vec::with_capacity(READ_CHUNK),
            pos: 0,
            eof: false,
            idle_timeout,
            idle_sleep: None,
        }
    }

    pub fn buffered(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    fn consume(&mut self, n: usize) {
        self.pos += n;
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
    }

    /// Ensure buffered data is available. Ok(true) = data, Ok(false) = EOF.
    /// NOTE: returns Ok(true) immediately when the buffer is non-empty,
    /// without touching the socket. Callers that need *more* bytes than
    /// are currently buffered (e.g. a line that has not fully arrived)
    /// must use `poll_read_more` instead — looping on this method with a
    /// partially-buffered line would busy-spin.
    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        if !self.buffered().is_empty() {
            return Poll::Ready(Ok(true));
        }
        self.poll_read_more(cx)
    }

    /// Poll the underlying stream for more bytes and append them to the
    /// buffer, regardless of what is already buffered.
    /// Ok(true) = bytes appended, Ok(false) = EOF.
    ///
    /// Idle timeout (docs/security.md R-7): if no bytes arrive for
    /// `idle_timeout`, the wait fails with a TimedOut error instead of
    /// holding the connection forever (slow-dribble protection). The
    /// deadline measures the *gap* between bytes — it is re-armed
    /// after every successful read — so a long but steadily
    /// progressing transfer (e.g. a large git push over a slow link)
    /// is never cut off.
    fn poll_read_more(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        if self.eof {
            return Poll::Ready(Ok(false));
        }
        if self.idle_sleep.is_none() {
            self.idle_sleep = Some(Box::pin(tokio::time::sleep(self.idle_timeout)));
        }
        let mut tmp = [0u8; READ_CHUNK];
        let mut rb = ReadBuf::new(&mut tmp);
        match Pin::new(&mut self.inner).poll_read(cx, &mut rb) {
            Poll::Pending => {
                match self
                    .idle_sleep
                    .as_mut()
                    .expect("idle deadline armed above")
                    .as_mut()
                    .poll(cx)
                {
                    Poll::Ready(()) => {
                        self.idle_sleep = None;
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "read idle timeout",
                        )))
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            Poll::Ready(result) => {
                self.idle_sleep = None;
                match result {
                    Err(e) => Poll::Ready(Err(e)),
                    Ok(()) => {
                        let filled = rb.filled().len();
                        if filled == 0 {
                            self.eof = true;
                            Poll::Ready(Ok(false))
                        } else {
                            self.buf.extend_from_slice(rb.filled());
                            Poll::Ready(Ok(true))
                        }
                    }
                }
            }
        }
    }

    async fn fill_more(&mut self) -> io::Result<bool> {
        poll_fn(|cx| self.poll_read_more(cx)).await
    }

    /// Read one head (request or response). Returns Ok(None) on a clean
    /// EOF before any byte (peer closed an idle keep-alive connection).
    pub async fn read_head(&mut self) -> io::Result<Option<Head>> {
        loop {
            if let Some(idx) = find(&self.buffered(), b"\r\n\r\n") {
                let block = self.buffered()[..idx].to_vec();
                self.consume(idx + 4);
                return parse_head(&block).map(Some);
            }
            if self.buffered().len() > MAX_HEAD_BYTES {
                return Err(err("head too large"));
            }
            if !self.fill_more().await? {
                if self.buffered().is_empty() {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed in the middle of a head",
                ));
            }
        }
    }

    /// Read a single CRLF (or LF) terminated line, returned without the
    /// terminator. Used for chunk-size lines and trailers.
    pub async fn read_line(&mut self, max: usize) -> io::Result<Vec<u8>> {
        loop {
            if let Some(idx) = self.buffered().iter().position(|&b| b == b'\n') {
                let mut line = self.buffered()[..idx].to_vec();
                self.consume(idx + 1);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(line);
            }
            if self.buffered().len() > max {
                return Err(err("line too long"));
            }
            if !self.fill_more().await? {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed in the middle of a line",
                ));
            }
        }
    }

    /// Read exactly `n` bytes.
    pub async fn read_exact_vec(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            if !self.buffered().is_empty() {
                let take = (n - out.len()).min(self.buffered().len());
                let chunk = self.buffered()[..take].to_vec();
                out.extend_from_slice(&chunk);
                self.consume(take);
            } else if !self.fill_more().await? {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed in the middle of a body",
                ));
            }
        }
        Ok(out)
    }

    /// Read a whole body into memory, enforcing `limit`.
    pub async fn read_body(&mut self, framing: Framing, limit: u64) -> io::Result<Vec<u8>> {
        let mut stream = BodyStream::new(self, framing, Some(limit));
        let mut out = Vec::new();
        let mut chunk = [0u8; READ_CHUNK];
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
        }
        Ok(out)
    }

    /// Stream exactly `n` body bytes to `w`. Returns bytes written.
    pub async fn copy_n<W: AsyncWrite + Unpin>(&mut self, w: &mut W, mut n: u64) -> io::Result<u64> {
        let mut written = 0u64;
        while n > 0 {
            if self.buffered().is_empty() {
                if !self.fill_more().await? {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "connection closed in the middle of a body",
                    ));
                }
            }
            let take = (n as usize).min(self.buffered().len());
            let chunk = self.buffered()[..take].to_vec();
            self.consume(take);
            w.write_all(&chunk).await?;
            written += take as u64;
            n -= take as u64;
        }
        Ok(written)
    }

    /// Relay a chunked body byte-for-byte (chunk frames and trailers are
    /// forwarded unchanged). Returns the decoded byte count.
    pub async fn copy_chunked_relay<W: AsyncWrite + Unpin>(&mut self, w: &mut W) -> io::Result<u64> {
        let mut total = 0u64;
        loop {
            let line = self.read_line(8192).await?;
            w.write_all(&line).await?;
            w.write_all(b"\r\n").await?;
            let size_str = String::from_utf8_lossy(&line);
            let size_str = size_str.split(';').next().unwrap_or("").trim();
            let size = u64::from_str_radix(size_str, 16)
                .map_err(|_| err("malformed chunk size"))?;
            if size == 0 {
                // Trailers until an empty line.
                loop {
                    let trailer = self.read_line(8192).await?;
                    w.write_all(&trailer).await?;
                    w.write_all(b"\r\n").await?;
                    if trailer.is_empty() {
                        return Ok(total);
                    }
                }
            }
            self.copy_n(w, size).await?;
            total += size;
            let crlf = self.read_exact_vec(2).await?;
            w.write_all(&crlf).await?;
        }
    }

    /// Read raw bytes until EOF and write them out chunked-encoded.
    /// Used by the proxy when a backend response has no length framing
    /// (connection-close delimited) but the client connection stays open.
    pub async fn copy_encode_chunked<W: AsyncWrite + Unpin>(&mut self, w: &mut W) -> io::Result<u64> {
        let mut total = 0u64;
        loop {
            if self.buffered().is_empty() && !self.fill_more().await? {
                break;
            }
            let chunk = self.buffered().to_vec();
            let len = chunk.len();
            self.consume(len);
            w.write_all(format!("{len:x}\r\n").as_bytes()).await?;
            w.write_all(&chunk).await?;
            w.write_all(b"\r\n").await?;
            total += len as u64;
        }
        w.write_all(b"0\r\n\r\n").await?;
        Ok(total)
    }

}

impl<R: AsyncRead + Unpin + Send + 'static> ConnReader<R> {
    /// Turn this reader into a streaming body reader for the given framing.
    pub fn body_stream(self, framing: Framing, limit: Option<u64>) -> BodyStream {
        BodyStream::boxed(self, framing, limit)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

fn parse_head(block: &[u8]) -> io::Result<Head> {
    let text = String::from_utf8_lossy(block);
    let mut lines = text.split("\r\n");
    let start_line = lines.next().unwrap_or("").to_string();
    if start_line.is_empty() {
        return Err(err("empty head"));
    }
    let mut headers = Headers::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| err("malformed header line"))?;
        headers.append(name.trim(), value.trim());
    }
    Ok(Head {
        start_line,
        headers,
    })
}

// ---------------------------------------------------------------- BodyStream

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkState {
    SizeLine,
    Data(u64),
    DataCrlf,
    Trailer,
    Done,
}

/// Streaming reader for one message body. Decodes Content-Length and
/// chunked framing on the fly and enforces an optional byte limit.
/// Implements `AsyncRead`, so it can feed `tokio::io::copy` directly
/// (e.g. into a subprocess stdin for git-receive-pack).
pub struct BodyStream {
    reader: Option<ConnReader<BoxRead>>,
    framing: Framing,
    chunk_state: ChunkState,
    limit_left: Option<u64>,
    complete: bool,
}

impl BodyStream {
    fn new<R: AsyncRead + Unpin>(
        reader: &mut ConnReader<R>,
        framing: Framing,
        limit: Option<u64>,
    ) -> BodyReader<'_, R> {
        // Helper for read_body only: borrows the reader.
        BodyReader {
            reader,
            framing,
            chunk_state: ChunkState::SizeLine,
            limit_left: limit,
            complete: false,
        }
    }

    fn boxed<R: AsyncRead + Unpin + Send + 'static>(
        reader: ConnReader<R>,
        framing: Framing,
        limit: Option<u64>,
    ) -> BodyStream {
        let boxed: BoxRead = Box::new(reader.inner);
        let mut cr = ConnReader::new(boxed);
        cr.buf = reader.buf;
        cr.pos = reader.pos;
        cr.eof = reader.eof;
        cr.idle_timeout = reader.idle_timeout;
        BodyStream {
            reader: Some(cr),
            framing,
            chunk_state: ChunkState::SizeLine,
            limit_left: limit,
            complete: matches!(framing, Framing::Empty),
        }
    }

    /// True once the terminating bytes of the body have been consumed.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    fn poll_read_inner(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.complete {
            return Poll::Ready(Ok(()));
        }
        let reader = self.reader.as_mut().expect("body stream reader");
        match self.framing {
            Framing::Empty => {
                self.complete = true;
                Poll::Ready(Ok(()))
            }
            Framing::UntilClose => {
                // All remaining bytes are body.
                if reader.buffered().is_empty() {
                    match reader.poll_fill(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Ready(Ok(false)) => {
                            self.complete = true;
                            return Poll::Ready(Ok(()));
                        }
                        Poll::Ready(Ok(true)) => {}
                    }
                }
                let n = deliver(reader, buf, u64::MAX, &mut self.limit_left)?;
                if n == 0 {
                    self.complete = true;
                }
                Poll::Ready(Ok(()))
            }
            Framing::Length(remaining) => {
                if remaining == 0 {
                    self.complete = true;
                    return Poll::Ready(Ok(()));
                }
                if reader.buffered().is_empty() {
                    match reader.poll_fill(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Ready(Ok(false)) => {
                            return Poll::Ready(Err(err("body truncated")));
                        }
                        Poll::Ready(Ok(true)) => {}
                    }
                }
                let n = deliver(reader, buf, remaining, &mut self.limit_left)?;
                self.framing = Framing::Length(remaining - n as u64);
                if remaining - n as u64 == 0 {
                    self.complete = true;
                }
                Poll::Ready(Ok(()))
            }
            Framing::Chunked => self.poll_read_chunked(cx, buf),
        }
    }

    fn poll_read_chunked(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let reader = self.reader.as_mut().expect("body stream reader");
            match self.chunk_state {
                ChunkState::Done => {
                    self.complete = true;
                    return Poll::Ready(Ok(()));
                }
                ChunkState::Data(remaining) => {
                    if remaining == 0 {
                        self.chunk_state = ChunkState::DataCrlf;
                        continue;
                    }
                    if reader.buffered().is_empty() {
                        match reader.poll_fill(cx) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                            Poll::Ready(Ok(false)) => {
                                return Poll::Ready(Err(err("chunk truncated")));
                            }
                            Poll::Ready(Ok(true)) => {}
                        }
                    }
                    let reader = self.reader.as_mut().expect("body stream reader");
                    let n = deliver(reader, buf, remaining, &mut self.limit_left)?;
                    self.chunk_state = ChunkState::Data(remaining - n as u64);
                    return Poll::Ready(Ok(()));
                }
                ChunkState::DataCrlf => {
                    // Consume the CRLF after chunk data (tolerate bare LF).
                    let mut target = 0usize;
                    {
                        let data = reader.buffered();
                        if data.len() >= 2 {
                            if &data[..2] == b"\r\n" {
                                target = 2;
                            } else {
                                return Poll::Ready(Err(err("malformed chunk terminator")));
                            }
                        } else if data.len() == 1 {
                            if data[0] == b'\n' {
                                target = 1;
                            } else if data[0] != b'\r' {
                                return Poll::Ready(Err(err("malformed chunk terminator")));
                            }
                        }
                    }
                    if target > 0 {
                        reader.consume(target);
                        self.chunk_state = ChunkState::SizeLine;
                        continue;
                    }
                    match reader.poll_read_more(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Ready(Ok(false)) => {
                            return Poll::Ready(Err(err("chunk truncated")));
                        }
                        Poll::Ready(Ok(true)) => continue,
                    }
                }
                ChunkState::SizeLine | ChunkState::Trailer => {
                    // Accumulate one line from the buffer.
                    let in_trailer = self.chunk_state == ChunkState::Trailer;
                    if let Some(idx) = reader.buffered().iter().position(|&b| b == b'\n') {
                        let mut line = reader.buffered()[..idx].to_vec();
                        reader.consume(idx + 1);
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        if in_trailer {
                            if line.is_empty() {
                                self.chunk_state = ChunkState::Done;
                                self.complete = true;
                                return Poll::Ready(Ok(()));
                            }
                            continue; // discard trailer line
                        }
                        let text = String::from_utf8_lossy(&line);
                        let size_str = text.split(';').next().unwrap_or("").trim();
                        let size = u64::from_str_radix(size_str, 16)
                            .map_err(|_| err("malformed chunk size"))?;
                        if size == 0 {
                            self.chunk_state = ChunkState::Trailer;
                        } else {
                            self.chunk_state = ChunkState::Data(size);
                        }
                        continue;
                    }
                    if reader.buffered().len() > 8192 {
                        return Poll::Ready(Err(err("chunk size line too long")));
                    }
                    match reader.poll_read_more(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Ready(Ok(false)) => {
                            return Poll::Ready(Err(err("chunk truncated")));
                        }
                        Poll::Ready(Ok(true)) => continue,
                    }
                }
            }
        }
    }
}

/// Copy bytes from the reader's buffer into `buf`, bounded by `max` and
/// the stream limit. Returns the number of bytes delivered.
fn deliver<R: AsyncRead + Unpin>(
    reader: &mut ConnReader<R>,
    buf: &mut ReadBuf<'_>,
    max: u64,
    limit_left: &mut Option<u64>,
) -> io::Result<usize> {
    let want = (buf.remaining() as u64).min(max);
    if want == 0 {
        return Ok(0);
    }
    let avail = reader.buffered().len() as u64;
    let n = want.min(avail) as usize;
    if let Some(left) = limit_left {
        if n as u64 > *left {
            return Err(too_large("request body too large"));
        }
        *left -= n as u64;
    }
    let chunk = reader.buffered()[..n].to_vec();
    reader.consume(n);
    buf.put_slice(&chunk);
    Ok(n)
}

impl AsyncRead for BodyStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        this.poll_read_inner(cx, buf)
    }
}

/// Borrowed variant of the body-decoding logic, used by
/// `ConnReader::read_body` so the reader stays usable afterwards.
struct BodyReader<'a, R: AsyncRead + Unpin> {
    reader: &'a mut ConnReader<R>,
    framing: Framing,
    chunk_state: ChunkState,
    limit_left: Option<u64>,
    complete: bool,
}

impl<R: AsyncRead + Unpin> BodyReader<'_, R> {
    async fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut rb = ReadBuf::new(out);
        poll_fn(|cx| self.poll_read_sync(cx, &mut rb)).await?;
        Ok(rb.filled().len())
    }

    fn poll_read_sync(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.complete {
            return Poll::Ready(Ok(()));
        }
        match self.framing {
            Framing::Empty => {
                self.complete = true;
                Poll::Ready(Ok(()))
            }
            Framing::UntilClose => {
                if self.reader.buffered().is_empty() {
                    match self.reader.poll_fill(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Ready(Ok(false)) => {
                            self.complete = true;
                            return Poll::Ready(Ok(()));
                        }
                        Poll::Ready(Ok(true)) => {}
                    }
                }
                let n = deliver(self.reader, buf, u64::MAX, &mut self.limit_left)?;
                if n == 0 {
                    self.complete = true;
                }
                Poll::Ready(Ok(()))
            }
            Framing::Length(remaining) => {
                if remaining == 0 {
                    self.complete = true;
                    return Poll::Ready(Ok(()));
                }
                if self.reader.buffered().is_empty() {
                    match self.reader.poll_fill(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Ready(Ok(false)) => {
                            return Poll::Ready(Err(err("body truncated")));
                        }
                        Poll::Ready(Ok(true)) => {}
                    }
                }
                let n = deliver(self.reader, buf, remaining, &mut self.limit_left)?;
                self.framing = Framing::Length(remaining - n as u64);
                if remaining - n as u64 == 0 {
                    self.complete = true;
                }
                Poll::Ready(Ok(()))
            }
            Framing::Chunked => self.poll_read_chunked_sync(cx, buf),
        }
    }

    fn poll_read_chunked_sync(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            match self.chunk_state {
                ChunkState::Done => {
                    self.complete = true;
                    return Poll::Ready(Ok(()));
                }
                ChunkState::Data(remaining) => {
                    if remaining == 0 {
                        self.chunk_state = ChunkState::DataCrlf;
                        continue;
                    }
                    if self.reader.buffered().is_empty() {
                        match self.reader.poll_fill(cx) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                            Poll::Ready(Ok(false)) => {
                                return Poll::Ready(Err(err("chunk truncated")));
                            }
                            Poll::Ready(Ok(true)) => {}
                        }
                    }
                    let n = deliver(self.reader, buf, remaining, &mut self.limit_left)?;
                    self.chunk_state = ChunkState::Data(remaining - n as u64);
                    return Poll::Ready(Ok(()));
                }
                ChunkState::DataCrlf => {
                    let data = self.reader.buffered();
                    let mut target = 0usize;
                    if data.len() >= 2 {
                        if &data[..2] == b"\r\n" {
                            target = 2;
                        } else {
                            return Poll::Ready(Err(err("malformed chunk terminator")));
                        }
                    } else if data.len() == 1 {
                        if data[0] == b'\n' {
                            target = 1;
                        } else if data[0] != b'\r' {
                            return Poll::Ready(Err(err("malformed chunk terminator")));
                        }
                    }
                    if target > 0 {
                        self.reader.consume(target);
                        self.chunk_state = ChunkState::SizeLine;
                        continue;
                    }
                    match self.reader.poll_read_more(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Ready(Ok(false)) => {
                            return Poll::Ready(Err(err("chunk truncated")));
                        }
                        Poll::Ready(Ok(true)) => continue,
                    }
                }
                ChunkState::SizeLine | ChunkState::Trailer => {
                    let in_trailer = self.chunk_state == ChunkState::Trailer;
                    if let Some(idx) = self.reader.buffered().iter().position(|&b| b == b'\n') {
                        let mut line = self.reader.buffered()[..idx].to_vec();
                        self.reader.consume(idx + 1);
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        if in_trailer {
                            if line.is_empty() {
                                self.chunk_state = ChunkState::Done;
                                self.complete = true;
                                return Poll::Ready(Ok(()));
                            }
                            continue;
                        }
                        let text = String::from_utf8_lossy(&line);
                        let size_str = text.split(';').next().unwrap_or("").trim();
                        let size = u64::from_str_radix(size_str, 16)
                            .map_err(|_| err("malformed chunk size"))?;
                        if size == 0 {
                            self.chunk_state = ChunkState::Trailer;
                        } else {
                            self.chunk_state = ChunkState::Data(size);
                        }
                        continue;
                    }
                    if self.reader.buffered().len() > 8192 {
                        return Poll::Ready(Err(err("chunk size line too long")));
                    }
                    match self.reader.poll_read_more(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Ready(Ok(false)) => {
                            return Poll::Ready(Err(err("chunk truncated")));
                        }
                        Poll::Ready(Ok(true)) => continue,
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- text helpers

/// Percent-decode (`%XX`). In paths, `+` stays a literal plus.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1]);
            let lo = hex_val(bytes[i + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Decode one application/x-www-form-urlencoded component (`+` = space).
pub fn form_decode(input: &str) -> String {
    let replaced = input.replace('+', " ");
    percent_decode(&replaced)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse a query string or form body into key/value pairs (decoded).
pub fn parse_pairs(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if input.is_empty() {
        return out;
    }
    for pair in input.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        out.push((form_decode(k), form_decode(v)));
    }
    out
}

/// Convenience map view over parsed pairs (first value wins).
pub fn pairs_to_map(pairs: &[(String, String)]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (k, v) in pairs {
        map.entry(k.clone()).or_insert_with(|| v.clone());
    }
    map
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use tokio::io::ReadBuf;

    /// An AsyncRead that hands out at most `step` bytes per poll, so
    /// TCP segment boundaries can fall anywhere in the stream —
    /// including in the middle of a chunk-size line.
    struct Dribble {
        data: Vec<u8>,
        pos: usize,
        step: usize,
    }

    impl Dribble {
        fn new(data: &[u8], step: usize) -> Self {
            Dribble {
                data: data.to_vec(),
                pos: 0,
                step,
            }
        }
    }

    impl AsyncRead for Dribble {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.pos >= self.data.len() {
                return Poll::Ready(Ok(()));
            }
            let n = self
                .step
                .min(self.data.len() - self.pos)
                .min(buf.remaining());
            buf.put_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Poll::Ready(Ok(()))
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        let mut h = Headers::new();
        for (k, v) in pairs {
            h.append(k, v);
        }
        h
    }

    #[test]
    fn headers_are_case_insensitive() {
        let mut h = Headers::new();
        h.append("Content-Type", "text/html");
        h.append("X-Multi", "a");
        h.append("x-multi", "b");
        assert_eq!(h.get("content-type"), Some("text/html"));
        assert_eq!(h.get("CONTENT-TYPE"), Some("text/html"));
        assert_eq!(h.get_all("X-MULTI"), vec!["a", "b"]);
        assert!(h.contains("x-multi"));
        // set replaces all existing values.
        h.set("X-Multi", "only");
        assert_eq!(h.get_all("x-multi"), vec!["only"]);
        h.remove("x-multi");
        assert!(!h.contains("X-Multi"));
        assert_eq!(h.get("missing"), None);
    }

    #[test]
    fn head_request_and_response_parts() {
        let req = parse_head(b"GET /a/b?x=1 HTTP/1.1\r\nHost: example\r\nX-A: 1").unwrap();
        assert_eq!(req.request_parts().unwrap(), ("GET", "/a/b?x=1", "HTTP/1.1"));
        assert_eq!(req.headers.get("host"), Some("example"));

        let resp = parse_head(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0").unwrap();
        assert_eq!(resp.response_parts().unwrap(), ("HTTP/1.1", 404, "Not Found"));

        // Malformed inputs are errors, not panics.
        assert!(parse_head(b"GET").unwrap().request_parts().is_err());
        assert!(parse_head(b"GET / HTTP/1.1\r\nheader-without-colon").is_err());
        assert!(parse_head(b"").is_err());
    }

    #[test]
    fn framing_rules() {
        // Requests: chunked wins over Content-Length; CL 0 / absent = empty.
        assert_eq!(
            request_framing(&headers(&[("Transfer-Encoding", "chunked"), ("Content-Length", "5")])),
            Framing::Chunked
        );
        assert_eq!(
            request_framing(&headers(&[("Content-Length", "5")])),
            Framing::Length(5)
        );
        assert_eq!(
            request_framing(&headers(&[("Content-Length", "0")])),
            Framing::Empty
        );
        assert_eq!(request_framing(&headers(&[])), Framing::Empty);
        // Responses: HEAD / 1xx / 204 / 304 have no body.
        assert_eq!(response_framing("HEAD", 200, &headers(&[("Content-Length", "5")])), Framing::Empty);
        assert_eq!(response_framing("GET", 204, &headers(&[("Content-Length", "5")])), Framing::Empty);
        assert_eq!(response_framing("GET", 304, &headers(&[])), Framing::Empty);
        assert_eq!(
            response_framing("GET", 200, &headers(&[("Content-Length", "5")])),
            Framing::Length(5)
        );
        assert_eq!(response_framing("GET", 200, &headers(&[])), Framing::UntilClose);
    }

    #[test]
    fn percent_and_form_decoding() {
        assert_eq!(percent_decode("/a%20b/%E3%81%82"), "/a b/あ");
        assert_eq!(percent_decode("plus+stays"), "plus+stays");
        // Invalid / incomplete escapes are passed through literally.
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%4"), "%4");
        assert_eq!(form_decode("a+b%21"), "a b!");
    }

    #[test]
    fn parse_pairs_decodes_and_first_value_wins() {
        let pairs = parse_pairs("a=1&b=two+words&a=2&flag&c=%3D");
        assert_eq!(
            pairs,
            vec![
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "two words".to_string()),
                ("a".to_string(), "2".to_string()),
                ("flag".to_string(), "".to_string()),
                ("c".to_string(), "=".to_string()),
            ]
        );
        let map = pairs_to_map(&pairs);
        assert_eq!(map.get("a").map(|s| s.as_str()), Some("1"));
        assert!(parse_pairs("").is_empty());
    }

    #[test]
    fn hop_by_hop_headers_are_recognized() {
        assert!(is_hop_by_hop("Connection"));
        assert!(is_hop_by_hop("transfer-encoding"));
        assert!(is_hop_by_hop("TE"));
        assert!(!is_hop_by_hop("Content-Type"));
        assert!(!is_hop_by_hop("X-Forwarded-For"));
    }

    #[tokio::test]
    async fn read_head_then_length_body_and_pipelined_head() {
        let raw = b"POST /submit HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\n\r\nabcGET /next HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut reader = ConnReader::new(std::io::Cursor::new(raw.to_vec()));
        let head = reader.read_head().await.unwrap().unwrap();
        assert_eq!(head.request_parts().unwrap().0, "POST");
        let body = reader.read_body(Framing::Length(3), 100).await.unwrap();
        assert_eq!(body, b"abc");
        // The pipelined second head is still intact (keep-alive).
        let head2 = reader.read_head().await.unwrap().unwrap();
        assert_eq!(head2.request_parts().unwrap().1, "/next");
        // Clean EOF after that: Ok(None).
        assert!(reader.read_head().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn chunked_body_with_extension_and_trailer() {
        let raw = b"4\r\nWiki\r\n5;ext=1\r\npedia\r\n0\r\nX-Trailer: v\r\n\r\n";
        let mut reader = ConnReader::new(std::io::Cursor::new(raw.to_vec()));
        let body = reader.read_body(Framing::Chunked, 1000).await.unwrap();
        assert_eq!(body, b"Wikipedia");
    }

    #[tokio::test]
    async fn chunked_body_split_across_tiny_segments() {
        // Regression: a chunk-size line split across TCP segments used
        // to spin the decoder at 100% CPU. One byte per read is the
        // worst case.
        let raw = b"a\r\n0123456789\r\n3\r\nend\r\n0\r\n\r\n";
        let mut reader = ConnReader::new(Dribble::new(raw, 1));
        let body = reader.read_body(Framing::Chunked, 1000).await.unwrap();
        assert_eq!(body, b"0123456789end");
    }

    #[tokio::test]
    async fn body_limit_is_enforced() {
        let raw = b"0123456789";
        let mut reader = ConnReader::new(std::io::Cursor::new(raw.to_vec()));
        let res = reader.read_body(Framing::Length(10), 4).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn truncated_length_body_is_an_error() {
        let raw = b"abc";
        let mut reader = ConnReader::new(std::io::Cursor::new(raw.to_vec()));
        let res = reader.read_body(Framing::Length(10), 100).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn truncated_chunk_is_an_error() {
        let raw = b"5\r\nab";
        let mut reader = ConnReader::new(std::io::Cursor::new(raw.to_vec()));
        let res = reader.read_body(Framing::Chunked, 100).await;
        assert!(res.is_err());
    }

    /// An AsyncRead that never delivers bytes and never wakes on its
    /// own; only the reader's idle deadline can end the wait.
    struct Stall;

    impl AsyncRead for Stall {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn body_read_times_out_when_peer_stalls() {
        // R-7 regression: a peer that opens a body and then goes
        // silent must not hold the connection forever.
        let mut reader = ConnReader::with_idle_timeout(Stall, Duration::from_millis(50));
        let res = reader.read_body(Framing::Length(10), 100).await;
        let err = res.expect_err("a stalled body read must fail");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn progressing_reads_are_not_cut_by_the_idle_timeout() {
        // Bytes that keep arriving (even slowly split) reset the idle
        // deadline: the timeout measures gaps, not total duration.
        let raw = b"0123456789";
        let mut reader =
            ConnReader::with_idle_timeout(Dribble::new(raw, 1), Duration::from_millis(50));
        let body = reader.read_body(Framing::Length(10), 100).await.unwrap();
        assert_eq!(body, b"0123456789");
    }
}
