//! Git LFS server: the Batch API and the `basic` transfer adapter
//! (docs/lfs-design.md).
//!
//! Routes (all under a repository's git address, so `<repo>.git`):
//!
//! ```text
//! POST <repo>.git/info/lfs/objects/batch   negotiate uploads / downloads
//! PUT  <repo>.git/info/lfs/objects/<oid>   upload one object (streamed)
//! GET  <repo>.git/info/lfs/objects/<oid>   download one object (streamed)
//! POST <repo>.git/info/lfs/verify          confirm an upload
//! ```
//!
//! Authentication and authorization are the git transport's own
//! (`git_http::authorize`: HTTP Basic with an API token or the password,
//! project membership, read-only tokens cannot upload; a CI runner token
//! may download, like it may clone). Objects live in
//! `<lfs_dir>/<repo_id>/objects/<aa>/<bb>/<oid>`, one store per
//! repository, written through a temporary file in the same store and
//! renamed into place only after the SHA-256 and the size have been
//! checked while the body streamed in.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use kunitokotachi::{Request, Response, ResponseBody};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::db::{Project, Repository};
use crate::git_http;
use crate::ukemochi::{json_escape, parse_json, JVal};
use crate::{futsunushi, AppState};

const LFS_JSON: &str = "application/vnd.git-lfs+json";
/// Most objects one batch request may carry (git-lfs sends 100).
pub const MAX_BATCH_OBJECTS: usize = 1000;
/// Largest JSON body the batch route buffers.
pub const BATCH_BODY_LIMIT: u64 = 1024 * 1024;
/// Largest JSON body the verify route buffers.
pub const VERIFY_BODY_LIMIT: u64 = 16 * 1024;
/// Deepest JSON nesting accepted (the shared parser is recursive).
const MAX_JSON_DEPTH: usize = 16;

// ---------------------------------------------------------------- helpers

/// A SHA-256 object id: exactly 64 lowercase hex digits. Checked before
/// an oid is ever used to build a path.
pub fn valid_oid(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A size as the batch request carries it: a non-negative whole number
/// that an f64 holds exactly (the shared JSON parser reads numbers as
/// f64, so anything above 2^53 is refused).
fn size_of(v: &JVal) -> Option<u64> {
    match v {
        JVal::Num(n) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n <= 9_007_199_254_740_991.0 => {
            Some(*n as u64)
        }
        _ => None,
    }
}

/// Reject absurdly nested JSON before the recursive parser sees it.
fn json_depth_ok(body: &[u8]) -> bool {
    let (mut depth, mut max) = (0usize, 0usize);
    for &b in body {
        match b {
            b'[' | b'{' => {
                depth += 1;
                max = max.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    max <= MAX_JSON_DEPTH
}

fn parse_body(body: &[u8]) -> Result<JVal, Response> {
    if !json_depth_ok(body) {
        return Err(lfs_error(400, "JSON is nested too deeply"));
    }
    parse_json(body).map_err(|e| lfs_error(400, &format!("invalid JSON: {e}")))
}

fn lfs_json(status: u16, body: String) -> Response {
    Response::bytes(status, LFS_JSON, body.into_bytes())
}

/// An LFS-shaped error: `{"message": ...}` with the LFS media type.
pub fn lfs_error(status: u16, message: &str) -> Response {
    let mut r = lfs_json(status, format!("{{\"message\":\"{}\"}}", json_escape(message)));
    if status == 401 {
        r = r
            .header("lfs-authenticate", "Basic realm=\"Okuninushi\"")
            .header("www-authenticate", "Basic realm=\"Okuninushi\"");
    }
    r
}

/// Re-shape a plain-text error from the git authorization code into an
/// LFS error, keeping the status and the auth challenge.
fn reshape(resp: Response) -> Response {
    let text = match &resp.body {
        ResponseBody::Bytes(b) => String::from_utf8_lossy(b).trim().to_string(),
        _ => String::new(),
    };
    let msg = if text.is_empty() { "request refused".to_string() } else { text };
    lfs_error(resp.status, &msg)
}

/// Resolve the repository and check the caller. `write` = upload.
/// A CI runner token may download (never upload), like it may clone.
fn authz(
    state: &AppState,
    req: &Request,
    write: bool,
) -> Result<(Project, Repository), Response> {
    let project_key = req.param("project").unwrap_or("").to_string();
    let repo_segment = req.param("repo").unwrap_or("").to_string();
    match git_http::runner_read_target(state, req, &project_key, &repo_segment) {
        Some(Ok((p, r))) => {
            if write {
                return Err(lfs_error(403, "runner tokens are read-only"));
            }
            return Ok((p, r));
        }
        Some(Err(resp)) => return Err(reshape(resp)),
        None => {}
    }
    git_http::authorize(state, req, &project_key, &repo_segment, write)
        .map(|(_user, p, r)| (p, r))
        .map_err(reshape)
}

/// `scheme://host` for the absolute hrefs. Behind ukihashi (a trusted
/// proxy reporting `X-Forwarded-Proto: https`) this is https; a plain
/// direct deployment stays http. The host is validated because it ends
/// up inside a JSON string the client will fetch.
fn base_url(state: &AppState, req: &Request) -> Option<String> {
    let trusted = futsunushi::peer_is_trusted_proxy(state, req);
    let host = if trusted {
        req.headers
            .get("x-forwarded-host")
            .or_else(|| req.headers.get("host"))
    } else {
        req.headers.get("host")
    }?
    .trim();
    let ok = !host.is_empty()
        && host.len() <= 255
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    if !ok {
        return None;
    }
    let scheme = if futsunushi::request_is_https(state, req) { "https" } else { "http" };
    Some(format!("{scheme}://{host}"))
}

// ---------------------------------------------------------------- storage

fn objects_dir(root: &Path, repo_id: i64) -> PathBuf {
    root.join(repo_id.to_string()).join("objects")
}

fn tmp_dir(root: &Path, repo_id: i64) -> PathBuf {
    root.join(repo_id.to_string()).join("tmp")
}

/// Where an object lives. `oid` must already be `valid_oid`.
pub fn object_path(root: &Path, repo_id: i64, oid: &str) -> PathBuf {
    objects_dir(root, repo_id)
        .join(&oid[0..2])
        .join(&oid[2..4])
        .join(oid)
}

/// Size of a stored object, if present.
fn stored_size(root: &Path, repo_id: i64, oid: &str) -> Option<u64> {
    std::fs::metadata(object_path(root, repo_id, oid))
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

type UsageMap = Mutex<HashMap<(PathBuf, i64), u64>>;

fn usage_cache() -> &'static UsageMap {
    static CACHE: OnceLock<UsageMap> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Walk one repository's objects and add up their sizes (temporary files
/// are not counted).
fn scan_usage(root: &Path, repo_id: i64) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![objects_dir(root, repo_id)];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                stack.push(entry.path());
            } else if md.is_file() {
                total += md.len();
            }
        }
    }
    total
}

/// Bytes a repository's LFS store holds. The first call after the
/// process starts walks the store; later calls read a counter that
/// every successful upload advances (docs/lfs-design.md, "quota").
pub fn repo_usage(root: &Path, repo_id: i64) -> u64 {
    let key = (root.to_path_buf(), repo_id);
    if let Some(v) = usage_cache().lock().unwrap().get(&key) {
        return *v;
    }
    let scanned = scan_usage(root, repo_id); // outside the lock: may be slow
    let mut g = usage_cache().lock().unwrap();
    *g.entry(key).or_insert(scanned)
}

fn add_usage(root: &Path, repo_id: i64, n: u64) {
    let key = (root.to_path_buf(), repo_id);
    let mut g = usage_cache().lock().unwrap();
    if let Some(v) = g.get_mut(&key) {
        *v += n;
    }
}

/// Why a stored upload was refused.
#[derive(Debug, PartialEq)]
pub enum StoreErr {
    /// SHA-256 or size of the received bytes differs from the claim (422).
    Mismatch(String),
    /// More bytes than the per-object limit (413).
    TooLarge,
    /// More bytes than the repository still has room for (507).
    QuotaExceeded,
    /// The connection broke or the body was malformed (400).
    Read(String),
    /// Local disk trouble (500).
    Io(String),
}

#[derive(Debug, PartialEq)]
pub enum StoreOk {
    /// Newly stored, this many bytes.
    Stored(u64),
    /// The object was already there; nothing written.
    Existed,
}

/// Removes the temporary file unless it was renamed into place.
struct TmpGuard(Option<PathBuf>);
impl Drop for TmpGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Stream `body` into the repository's store as object `oid`.
///
/// The bytes go to a temporary file inside the store (same file system,
/// so the final rename is atomic) while the SHA-256 and the length are
/// computed; the object is renamed to its final name only when both match
/// the claim. Every failure leaves no temporary file behind.
/// `expected_size` is what the caller promised (query or Content-Length);
/// `max_object` and `quota_left` cap what is read.
pub async fn store_object<R: AsyncRead + Unpin>(
    root: &Path,
    repo_id: i64,
    oid: &str,
    expected_size: Option<u64>,
    max_object: u64,
    quota_left: u64,
    mut body: R,
) -> Result<StoreOk, StoreErr> {
    debug_assert!(valid_oid(oid));
    let final_path = object_path(root, repo_id, oid);
    if final_path.is_file() {
        return Ok(StoreOk::Existed);
    }
    let tdir = tmp_dir(root, repo_id);
    std::fs::create_dir_all(&tdir).map_err(|e| StoreErr::Io(e.to_string()))?;
    let tmp_path = tdir.join(format!("{oid}.{:016x}.part", rand::random::<u64>()));
    let mut guard = TmpGuard(Some(tmp_path.clone()));
    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(|e| StoreErr::Io(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match body.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                return Err(if e.to_string().contains("too large") {
                    StoreErr::TooLarge
                } else {
                    StoreErr::Read(e.to_string())
                })
            }
        };
        total += n as u64;
        if total > max_object {
            return Err(StoreErr::TooLarge);
        }
        if total > quota_left {
            return Err(StoreErr::QuotaExceeded);
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .await
            .map_err(|e| StoreErr::Io(e.to_string()))?;
    }
    file.flush().await.map_err(|e| StoreErr::Io(e.to_string()))?;
    drop(file);
    if let Some(want) = expected_size {
        if want != total {
            return Err(StoreErr::Mismatch(format!(
                "received {total} bytes but {want} were announced"
            )));
        }
    }
    let got = hex::encode(hasher.finalize());
    if got != oid {
        return Err(StoreErr::Mismatch(format!("sha256 mismatch: the body hashes to {got}")));
    }
    if let Some(parent) = final_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| StoreErr::Io(e.to_string()))?;
    }
    match std::fs::rename(&tmp_path, &final_path) {
        Ok(()) => {
            guard.0 = None;
            Ok(StoreOk::Stored(total))
        }
        // Lost a race with a parallel upload of the same object (or the
        // platform refuses to replace an open file): the content is
        // identical by construction, so the object is there either way.
        Err(_) if final_path.is_file() => Ok(StoreOk::Existed),
        Err(e) => Err(StoreErr::Io(e.to_string())),
    }
}

// ---------------------------------------------------------------- batch

struct BatchObject {
    oid: String,
    size: u64,
    /// Set when the entry itself is malformed.
    bad: Option<String>,
}

fn object_error(oid: &str, size: u64, code: u16, msg: &str) -> String {
    format!(
        "{{\"oid\":\"{}\",\"size\":{size},\"error\":{{\"code\":{code},\"message\":\"{}\"}}}}",
        json_escape(oid),
        json_escape(msg)
    )
}

/// `POST <repo>.git/info/lfs/objects/batch`
pub async fn batch(state: AppState, req: Request) -> Response {
    let doc = match parse_body(req.body()) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let op = match doc.get("operation").and_then(|v| v.as_str()) {
        Some("upload") => true,
        Some("download") => false,
        _ => return lfs_error(422, "operation must be \"upload\" or \"download\""),
    };
    let (_project, repo) = match authz(&state, &req, op) {
        Ok(x) => x,
        Err(r) => return r,
    };
    if let Some(JVal::Arr(ts)) = doc.get("transfers") {
        if !ts.is_empty() && !ts.iter().any(|t| t.as_str() == Some("basic")) {
            return lfs_error(422, "only the basic transfer adapter is supported");
        }
    }
    // A missing or null hash_algo means sha256.
    let hash_mismatch = match doc.get("hash_algo") {
        Some(JVal::Str(s)) => s != "sha256",
        _ => false,
    };
    let Some(items) = doc.get("objects").and_then(|v| v.as_arr()) else {
        return lfs_error(422, "objects must be an array");
    };
    if items.len() > MAX_BATCH_OBJECTS {
        return lfs_error(413, &format!("at most {MAX_BATCH_OBJECTS} objects per batch"));
    }
    let objects: Vec<BatchObject> = items
        .iter()
        .map(|it| {
            let oid = it.get("oid").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let size = it.get("size").and_then(size_of);
            let bad = if !valid_oid(&oid) {
                Some("oid must be 64 lowercase hex digits (sha256)".to_string())
            } else if size.is_none() {
                Some("size must be a non-negative integer".to_string())
            } else {
                None
            };
            BatchObject { oid, size: size.unwrap_or(0), bad }
        })
        .collect();
    let Some(base) = base_url(&state, &req) else {
        return lfs_error(400, "missing or invalid Host header");
    };
    let project_key = req.param("project").unwrap_or("");
    let repo_segment = req.param("repo").unwrap_or("");
    let prefix = format!("{base}/{project_key}/{repo_segment}/info/lfs");
    let root = state.config.lfs_dir.clone();
    let (max_object, max_repo) = (state.config.lfs_max_object, state.config.lfs_max_repo);
    let usage_root = root.clone();
    let rid = repo.id;
    let usage = if op {
        tokio::task::spawn_blocking(move || repo_usage(&usage_root, rid))
            .await
            .unwrap_or(0)
    } else {
        0
    };

    let mut pending = 0u64; // bytes announced by new uploads so far
    let mut out: Vec<String> = Vec::with_capacity(objects.len());
    for o in &objects {
        if let Some(msg) = &o.bad {
            out.push(object_error(&o.oid, o.size, 422, msg));
            continue;
        }
        if hash_mismatch {
            out.push(object_error(&o.oid, o.size, 409, "hash_algo must be sha256"));
            continue;
        }
        let have = stored_size(&root, repo.id, &o.oid);
        if !op {
            match have {
                Some(len) => out.push(format!(
                    "{{\"oid\":\"{oid}\",\"size\":{len},\"actions\":{{\"download\":{{\"href\":\"{prefix}/objects/{oid}\"}}}}}}",
                    oid = o.oid
                )),
                None => out.push(object_error(&o.oid, o.size, 404, "object not found")),
            }
            continue;
        }
        // upload
        match have {
            Some(len) if len == o.size => {
                // Already stored: no actions, the client skips it.
                out.push(format!("{{\"oid\":\"{}\",\"size\":{}}}", o.oid, o.size));
                continue;
            }
            Some(_) => {
                out.push(object_error(
                    &o.oid,
                    o.size,
                    422,
                    "an object with this oid is stored with a different size",
                ));
                continue;
            }
            None => {}
        }
        if o.size > max_object {
            out.push(object_error(
                &o.oid,
                o.size,
                422,
                &format!("object is larger than the {max_object}-byte limit"),
            ));
            continue;
        }
        if max_repo > 0 && usage.saturating_add(pending).saturating_add(o.size) > max_repo {
            out.push(object_error(
                &o.oid,
                o.size,
                422,
                "the repository's LFS storage quota would be exceeded",
            ));
            continue;
        }
        pending += o.size;
        out.push(format!(
            "{{\"oid\":\"{oid}\",\"size\":{size},\"actions\":{{\"upload\":{{\"href\":\"{prefix}/objects/{oid}?size={size}\"}},\"verify\":{{\"href\":\"{prefix}/verify\"}}}}}}",
            oid = o.oid,
            size = o.size
        ));
    }
    lfs_json(
        200,
        format!(
            "{{\"transfer\":\"basic\",\"hash_algo\":\"sha256\",\"objects\":[{}]}}",
            out.join(",")
        ),
    )
}

// ---------------------------------------------------------------- transfer

fn oid_param(req: &Request) -> Result<String, Response> {
    let oid = req.param("oid").unwrap_or("");
    if valid_oid(oid) {
        Ok(oid.to_string())
    } else {
        Err(lfs_error(404, "object not found"))
    }
}

/// Bodies up to this size are read and discarded when an upload is
/// refused before its body was consumed. The streaming route closes the
/// connection after answering; closing with unread request bytes makes
/// the peer's TCP stack reset the connection and the client may never see
/// the status line. Bigger bodies are not drained (the refusal wins).
const DRAIN_LIMIT: u64 = 1024 * 1024;

async fn drain_small(req: &mut Request) {
    let small = req
        .headers
        .get("content-length")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|n| n <= DRAIN_LIMIT)
        .unwrap_or(false);
    if !small {
        return;
    }
    if let Some(mut body) = req.take_body_stream() {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut sink = [0u8; 16 * 1024];
            while matches!(body.read(&mut sink).await, Ok(n) if n > 0) {}
        })
        .await;
    }
}

/// `PUT <repo>.git/info/lfs/objects/<oid>[?size=N]`
pub async fn upload(state: AppState, mut req: Request) -> Response {
    let resp = upload_inner(&state, &mut req).await;
    if resp.status >= 400 {
        drain_small(&mut req).await;
    }
    resp
}

async fn upload_inner(state: &AppState, req: &mut Request) -> Response {
    let state = state.clone();
    let (_project, repo) = match authz(&state, req, true) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let oid = match oid_param(&req) {
        Ok(o) => o,
        Err(r) => return r,
    };
    let root = state.config.lfs_dir.clone();
    let (max_object, max_repo) = (state.config.lfs_max_object, state.config.lfs_max_repo);

    // The size the client announced: the href's ?size= (set by our batch
    // answer) and/or Content-Length. They must agree; both are checked
    // against the limits before a single body byte is read.
    let announced = match req.query_get("size") {
        Some(s) => match s.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => return lfs_error(400, "invalid size parameter"),
        },
        None => None,
    };
    let content_length = match req.headers.get("content-length") {
        Some(s) => match s.trim().parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => return lfs_error(400, "invalid Content-Length"),
        },
        None => None,
    };
    if let (Some(a), Some(c)) = (announced, content_length) {
        if a != c {
            return lfs_error(422, "Content-Length differs from the announced size");
        }
    }
    let expected = announced.or(content_length);
    if expected.map(|n| n > max_object).unwrap_or(false) {
        return lfs_error(413, &format!("object is larger than the {max_object}-byte limit"));
    }
    let usage_root = root.clone();
    let rid = repo.id;
    let usage = tokio::task::spawn_blocking(move || repo_usage(&usage_root, rid))
        .await
        .unwrap_or(0);
    let quota_left = if max_repo == 0 { u64::MAX } else { max_repo.saturating_sub(usage) };
    if expected.map(|n| n > quota_left).unwrap_or(false) {
        return lfs_error(507, "the repository's LFS storage quota would be exceeded");
    }
    let Some(body) = req.take_body_stream() else {
        return lfs_error(500, "upload route is not streaming");
    };
    match store_object(&root, repo.id, &oid, expected, max_object, quota_left, body).await {
        Ok(StoreOk::Stored(n)) => {
            add_usage(&root, repo.id, n);
            Response::new(200)
        }
        Ok(StoreOk::Existed) => Response::new(200),
        Err(StoreErr::Mismatch(m)) => lfs_error(422, &m),
        Err(StoreErr::TooLarge) => {
            lfs_error(413, &format!("object is larger than the {max_object}-byte limit"))
        }
        Err(StoreErr::QuotaExceeded) => {
            lfs_error(507, "the repository's LFS storage quota would be exceeded")
        }
        Err(StoreErr::Read(m)) => lfs_error(400, &format!("upload interrupted: {m}")),
        Err(StoreErr::Io(m)) => {
            eprintln!("okuninushi: lfs store failed for repo {}: {m}", repo.id);
            lfs_error(500, "could not store the object")
        }
    }
}

/// `GET <repo>.git/info/lfs/objects/<oid>`
pub async fn download(state: AppState, req: Request) -> Response {
    let (_project, repo) = match authz(&state, &req, false) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let oid = match oid_param(&req) {
        Ok(o) => o,
        Err(r) => return r,
    };
    let path = object_path(&state.config.lfs_dir, repo.id, &oid);
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return lfs_error(404, "object not found")
        }
        Err(e) => {
            eprintln!("okuninushi: lfs open failed for repo {}: {e}", repo.id);
            return lfs_error(500, "could not read the object");
        }
    };
    let len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(_) => return lfs_error(500, "could not read the object"),
    };
    Response::stream(file, Some(len))
        .header("content-type", "application/octet-stream")
        .header("cache-control", "private, max-age=0")
}

/// `POST <repo>.git/info/lfs/verify` with `{"oid": ..., "size": ...}`.
pub async fn verify(state: AppState, req: Request) -> Response {
    let (_project, repo) = match authz(&state, &req, true) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let doc = match parse_body(req.body()) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let oid = doc.get("oid").and_then(|v| v.as_str()).unwrap_or("");
    let size = doc.get("size").and_then(size_of);
    if !valid_oid(oid) || size.is_none() {
        return lfs_error(422, "oid and size are required");
    }
    match stored_size(&state.config.lfs_dir, repo.id, oid) {
        Some(len) if Some(len) == size => lfs_json(200, "{}".to_string()),
        Some(_) => lfs_error(422, "stored size differs from the announced size"),
        None => lfs_error(404, "object not found"),
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sha(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    /// A throwaway directory under the process's temp dir, removed on drop.
    struct Scratch(PathBuf);
    impl std::ops::Deref for Scratch {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(tag: &str) -> Scratch {
        let p = std::env::temp_dir().join(format!("okuninushi-lfs-unit-{tag}-{:08x}", rand::random::<u32>()));
        std::fs::create_dir_all(&p).unwrap();
        Scratch(p)
    }

    #[test]
    fn oid_validation() {
        assert!(valid_oid(&sha(b"x")));
        assert!(!valid_oid(&sha(b"x").to_uppercase()));
        assert!(!valid_oid("abc"));
        assert!(!valid_oid(&format!("{}g", &sha(b"x")[..63])));
        assert!(!valid_oid(&format!("../{}", &sha(b"x")[..61])));
    }

    #[test]
    fn size_validation() {
        assert_eq!(size_of(&JVal::Num(0.0)), Some(0));
        assert_eq!(size_of(&JVal::Num(12.0)), Some(12));
        assert_eq!(size_of(&JVal::Num(-1.0)), None);
        assert_eq!(size_of(&JVal::Num(1.5)), None);
        assert_eq!(size_of(&JVal::Num(1e300)), None);
        assert_eq!(size_of(&JVal::Num(f64::NAN)), None);
        assert_eq!(size_of(&JVal::Str("1".into())), None);
    }

    #[test]
    fn json_depth_guard() {
        assert!(json_depth_ok(b"{\"a\":[{\"b\":1}]}"));
        assert!(!json_depth_ok(&vec![b'['; 5000]));
    }

    #[test]
    fn object_path_is_fanned_out_by_oid() {
        let oid = sha(b"hello");
        let p = object_path(Path::new("/x"), 7, &oid);
        let s = p.to_string_lossy().replace('\\', "/");
        assert!(s.ends_with(&format!("/7/objects/{}/{}/{}", &oid[0..2], &oid[2..4], oid)), "{s}");
    }

    #[test]
    fn error_body_is_json() {
        let r = lfs_error(401, "no \"way\"");
        assert_eq!(r.status, 401);
        assert!(r.headers.get("lfs-authenticate").is_some());
        match r.body {
            ResponseBody::Bytes(b) => assert_eq!(String::from_utf8(b).unwrap(), "{\"message\":\"no \\\"way\\\"\"}"),
            _ => panic!("expected bytes"),
        }
    }

    #[tokio::test]
    async fn store_accepts_matching_object_and_is_idempotent() {
        let root = scratch("ok");
        let data = b"hello lfs world".to_vec();
        let oid = sha(&data);
        let r = store_object(&root, 1, &oid, Some(data.len() as u64), 1 << 20, u64::MAX, Cursor::new(data.clone())).await;
        assert_eq!(r, Ok(StoreOk::Stored(data.len() as u64)));
        assert_eq!(std::fs::read(object_path(&root, 1, &oid)).unwrap(), data);
        assert_eq!(repo_usage(&root, 1), data.len() as u64);
        let again = store_object(&root, 1, &oid, None, 1 << 20, u64::MAX, Cursor::new(data.clone())).await;
        assert_eq!(again, Ok(StoreOk::Existed));
        // another repository's store does not see it
        assert!(stored_size(&root, 2, &oid).is_none());
    }

    #[tokio::test]
    async fn store_rejects_sha_mismatch_and_leaves_nothing() {
        let root = scratch("sha");
        let data = b"payload".to_vec();
        let wrong = sha(b"something else");
        let r = store_object(&root, 1, &wrong, Some(data.len() as u64), 1 << 20, u64::MAX, Cursor::new(data)).await;
        assert!(matches!(r, Err(StoreErr::Mismatch(_))), "{r:?}");
        assert!(stored_size(&root, 1, &wrong).is_none());
        let leftovers = std::fs::read_dir(tmp_dir(&root, 1)).map(|d| d.count()).unwrap_or(0);
        assert_eq!(leftovers, 0, "temporary files must not be left behind");
    }

    #[tokio::test]
    async fn store_rejects_size_mismatch_limit_and_quota() {
        let root = scratch("lim");
        let data = vec![7u8; 1000];
        let oid = sha(&data);
        let r = store_object(&root, 1, &oid, Some(999), 1 << 20, u64::MAX, Cursor::new(data.clone())).await;
        assert!(matches!(r, Err(StoreErr::Mismatch(_))), "{r:?}");
        let r = store_object(&root, 1, &oid, None, 999, u64::MAX, Cursor::new(data.clone())).await;
        assert_eq!(r, Err(StoreErr::TooLarge));
        let r = store_object(&root, 1, &oid, None, 1 << 20, 500, Cursor::new(data.clone())).await;
        assert_eq!(r, Err(StoreErr::QuotaExceeded));
        assert!(stored_size(&root, 1, &oid).is_none());
        let leftovers = std::fs::read_dir(tmp_dir(&root, 1)).map(|d| d.count()).unwrap_or(0);
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn scan_counts_only_objects() {
        let root = scratch("scan");
        let oid = sha(b"abc");
        let p = object_path(&root, 9, &oid);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"12345").unwrap();
        std::fs::create_dir_all(tmp_dir(&root, 9)).unwrap();
        std::fs::write(tmp_dir(&root, 9).join("x.part"), b"zzzzzzzz").unwrap();
        assert_eq!(scan_usage(&root, 9), 5);
        assert_eq!(scan_usage(&root, 10), 0);
    }
}
