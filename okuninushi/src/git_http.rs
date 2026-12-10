//! Git smart-HTTP transport.
//!
//! Relays `info/refs`, `git-upload-pack` and `git-receive-pack` to the git
//! CLI using the stateless-rpc protocol (DESIGN.md sections 3 and 5.1).
//! All repositories are private: every git request must carry
//! HTTP Basic credentials — either the account password or an API token
//! (as the password) of a project member. Session cookies are deliberately
//! NOT accepted here, which also makes these endpoints CSRF-immune.
//!
//! Request bodies are streamed into the git subprocess's stdin and its
//! stdout is streamed back as the response (kunitokotachi streaming routes), so
//! large pushes never sit fully in memory.

use kunitokotachi::{Headers, Request, Response};
use base64::Engine;
use std::io;
use std::pin::Pin;
use std::process::Stdio;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::process::Command;

use crate::futsunushi;
use crate::db::{self, Project, Repository, User};
use crate::AppState;

fn unauthorized() -> Response {
    Response::text(401, "authentication required\n")
        .header("www-authenticate", "Basic realm=\"Okuninushi\"")
}

fn plain(status: u16, msg: &str) -> Response {
    Response::text(status, msg)
}

/// Outcome of a Basic-auth attempt, distinguishing "rate limited"
/// from plain failure so callers can answer 429 (docs/security.md
/// R-2). Requests without (parseable) Basic credentials are plain
/// failures and are NOT counted: they cost no password verification
/// and challenging them is the normal protocol flow.
pub(crate) enum AuthOutcome {
    /// Authenticated. The second field carries the API token's
    /// stored scopes when the secret was an API token, or None when
    /// the account password was used (passwords are never
    /// scope-restricted). Interpret with `futsunushi::token_scope`
    /// to determine which operations the token permits.
    User(User, Option<String>),
    Rejected,
    Blocked,
}

/// Authenticate a git/API request from its Basic credentials, with
/// failure rate limiting. Also reused by the REST API.
///
/// Failures are counted per (client IP, login) pair — 20 within
/// 15 minutes blocks further attempts for that pair, checked BEFORE
/// any password verification so a blocked attacker costs no argon2
/// work. Keying by the pair (not the IP alone) keeps one account's
/// failures from locking out other users behind the same NAT, while
/// password guessing against one account is still throttled. A
/// successful authentication clears the pair's counter.
pub(crate) fn authenticate(state: &AppState, req: &Request) -> AuthOutcome {
    let Some((login, secret)) = parse_basic(&req.headers) else {
        return AuthOutcome::Rejected;
    };
    let key = format!("{}|{}", futsunushi::client_ip(state, req), login);
    if state.auth_limiter.is_blocked(&key) {
        return AuthOutcome::Blocked;
    }
    let conn = match state.db.lock() {
        Ok(c) => c,
        Err(_) => return AuthOutcome::Rejected,
    };
    let user = match db::user_by_login(&conn, &login) {
        Ok(Some(u)) => u,
        _ => {
            state.auth_limiter.record_failure(&key);
            return AuthOutcome::Rejected;
        }
    };
    // Disabled accounts cannot authenticate at all;
    // rejecting before the password check also saves the argon2
    // work. Not counted as a failure: the credentials may be right.
    if !db::user_is_active(&conn, user.id).unwrap_or(false) {
        return AuthOutcome::Rejected;
    }
    // API token first (cheap hash lookup), then the account password.
    let (ok, scopes) = match db::api_token_auth(&conn, &futsunushi::sha256_hex(&secret)) {
        Ok(Some((uid, sc))) if uid == user.id => (true, Some(sc)),
        _ => (futsunushi::verify_password(&secret, &user.password_hash), None),
    };
    if ok {
        state.auth_limiter.clear(&key);
        db::set_journal_actor(&conn, &user);
        AuthOutcome::User(user, scopes)
    } else {
        state.auth_limiter.record_failure(&key);
        AuthOutcome::Rejected
    }
}

/// Extract (login, secret) from an `Authorization: Basic ...` header.
fn parse_basic(headers: &Headers) -> Option<(String, String)> {
    let authz = headers.get("authorization")?;
    let encoded = authz.strip_prefix("Basic ")?.trim();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (login, secret) = text.split_once(':')?;
    Some((login.to_string(), secret.to_string()))
}

fn too_many_attempts() -> Response {
    Response::text(429, "too many failed authentication attempts; try again later\n")
        .header("www-authenticate", "Basic realm=\"Okuninushi\"")
}

/// CI runner read access: a runner token
/// (Bearer) is valid for git-upload-pack on ALL repositories — the
/// runner clones only the repository named in its claimed job spec,
/// and the token is scoped to exactly this plus the CI API. Returns
/// None when the request carries no runner token (normal auth
/// applies), Some(Ok) for a valid token, Some(Err) when a runner
/// token was presented but the target does not resolve.
pub(crate) fn runner_read_target(
    state: &AppState,
    req: &Request,
    project_key: &str,
    repo_segment: &str,
) -> Option<Result<(Project, Repository), Response>> {
    let authz = req.headers.get("authorization")?;
    let token = authz.strip_prefix("Bearer ")?.trim();
    let conn = state.db.lock().ok()?;
    let runner = db::hayatama_by_token_hash(&conn, &futsunushi::sha256_hex(token))
        .ok()
        .flatten()?;
    let _ = db::touch_hayatama(&conn, runner.id);
    let repo_name = repo_segment.strip_suffix(".git")?;
    let resolved = (|| {
        let project = db::project_by_key(&conn, project_key)
            .map_err(|_| plain(500, "db error\n"))?
            .ok_or_else(|| plain(404, "not found\n"))?;
        let repo = db::repo_by_name(&conn, project.id, repo_name)
            .map_err(|_| plain(500, "db error\n"))?
            .ok_or_else(|| plain(404, "not found\n"))?;
        Ok((project, repo))
    })();
    Some(resolved)
}

/// When a repository is not at the requested
/// address but a `repo-move` redirect was recorded for it and the
/// caller authenticates as a member of the destination project,
/// answer with an HTTP redirect to the new address (301 for GET,
/// 308 for POST so the method and body survive the hop), the same
/// way GitHub keeps old remotes working after a transfer. Anyone
/// else keeps the plain 404.
fn moved_redirect(
    state: &AppState,
    req: &Request,
    project_key: &str,
    repo_name: &str,
) -> Option<Response> {
    let dest_key = {
        let conn = state.db.lock().unwrap();
        db::repo_redirect_target(&conn, project_key, repo_name)
            .ok()
            .flatten()?
    };
    let (user, _scopes) = match authenticate(state, req) {
        AuthOutcome::User(u, sc) => (u, sc),
        _ => return None,
    };
    let role = {
        let conn = state.db.lock().unwrap();
        let dest = db::project_by_key(&conn, &dest_key).ok().flatten()?;
        db::member_role(&conn, dest.id, &user).ok().flatten()?
    };
    let is_receive = req.path.ends_with("git-receive-pack")
        || req.query_get("service") == Some("git-receive-pack");
    if is_receive && role != "admin" && role != "developer" {
        return None;
    }
    let suffix = req.path.strip_prefix(&format!("/{project_key}/"))?;
    let mut url = format!("/{dest_key}/{suffix}");
    if let Some((_, q)) = req.target.split_once('?') {
        url.push('?');
        url.push_str(q);
    }
    let status = if req.method == "POST" { 308 } else { 301 };
    Some(Response::text(status, "").header("location", &url))
}

/// `authorize`, plus the moved-repository redirect when the
/// repository is simply not at this address any more.
fn authorize_or_redirect(
    state: &AppState,
    req: &Request,
    project_key: &str,
    repo_segment: &str,
    write: bool,
) -> Result<(User, Project, Repository), Response> {
    match authorize(state, req, project_key, repo_segment, write) {
        Ok(ok) => Ok(ok),
        Err(resp) => {
            if resp.status == 404 {
                let repo_name = repo_segment
                    .strip_suffix(".git")
                    .unwrap_or(repo_segment);
                if let Some(r) = moved_redirect(state, req, project_key, repo_name) {
                    return Err(r);
                }
            }
            Err(resp)
        }
    }
}

/// Resolve project + repository and check the caller's role.
/// `write` = receive-pack (needs admin/developer), otherwise any member.
pub(crate) fn authorize(
    state: &AppState,
    req: &Request,
    project_key: &str,
    repo_segment: &str,
    write: bool,
) -> Result<(User, Project, Repository), Response> {
    let (user, scopes) = match authenticate(state, req) {
        AuthOutcome::User(u, sc) => (u, sc),
        AuthOutcome::Blocked => return Err(too_many_attempts()),
        AuthOutcome::Rejected => return Err(unauthorized()),
    };
    // Token scopes: a read-only token may clone/fetch
    // but never push. Git-only and full tokens pass; password auth
    // (scopes = None) is unrestricted.
    if write
        && matches!(
            scopes.as_deref().map(futsunushi::token_scope),
            Some(futsunushi::TokenScope::ReadOnly)
        )
    {
        return Err(plain(403, "this token is read-only\n"));
    }
    let repo_name = repo_segment
        .strip_suffix(".git")
        .ok_or_else(|| plain(404, "not found\n"))?;
    let conn = state.db.lock().map_err(|_| plain(500, "db error\n"))?;
    let project = db::project_by_key(&conn, project_key)
        .map_err(|_| plain(500, "db error\n"))?
        .ok_or_else(|| plain(404, "not found\n"))?;
    let role = match db::member_role(&conn, project.id, &user)
        .map_err(|_| plain(500, "db error\n"))?
    {
        Some(r) => r,
        None => {
            // Same existence hiding + structured log as the API
            // and web surfaces.
            crate::access_log::log_not_member("git", &user, &project);
            return Err(plain(404, "not found\n"));
        }
    };
    if write && role != "admin" && role != "developer" {
        return Err(plain(403, "write access denied\n"));
    }
    let repo = db::repo_by_name(&conn, project.id, repo_name)
        .map_err(|_| plain(500, "db error\n"))?
        .ok_or_else(|| plain(404, "not found\n"))?;
    Ok((user, project, repo))
}

fn pkt_line(payload: &str) -> String {
    format!("{:04x}{}", payload.len() + 4, payload)
}

// ---------- gzip-encoded request bodies ----------

/// git's HTTP transport (remote-curl) sends large RPC requests —
/// notably the upload-pack request of a full clone, whose want list
/// covers every ref — with `Content-Encoding: gzip`. The body must
/// be decoded before it reaches the git subprocess; feeding the
/// compressed bytes through verbatim makes upload-pack abort with
/// "protocol error: bad line length character" and the clone fails
/// with "the remote end hung up unexpectedly". Small requests
/// (ls-remote, single-branch, shallow) stay below the client's
/// gzip threshold, which is why only full clones broke.
///
/// `GzipBodyStream` wraps the raw body stream and inflates it on
/// the fly, so the branch-protection peek and the stdin pump below
/// both see the plain pkt-line stream. The gzip member header is
/// parsed here (flate2's streaming decoder speaks raw DEFLATE);
/// the trailing CRC / size are not verified — a corrupt stream
/// still fails loudly in git's own protocol parsing.
struct GzipBodyStream {
    inner: kunitokotachi::BodyStream,
    decoder: flate2::Decompress,
    in_buf: Vec<u8>,
    in_pos: usize,
    inner_eof: bool,
    header_done: bool,
    /// The header parse asked for more bytes than the buffer holds.
    header_partial: bool,
    finished: bool,
}

/// Length of the gzip member header at the start of `bytes`, or
/// None when more bytes are needed to tell. Err on a malformed
/// header (bad magic, a compression method other than deflate,
/// reserved flag bits).
fn gzip_header_len(bytes: &[u8]) -> io::Result<Option<usize>> {
    if bytes.len() < 10 {
        if bytes.len() >= 2 && (bytes[0] != 0x1f || bytes[1] != 0x8b) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gzip request body: bad magic",
            ));
        }
        if bytes.len() >= 3 && bytes[2] != 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gzip request body: unknown compression method",
            ));
        }
        return Ok(None);
    }
    if bytes[0] != 0x1f || bytes[1] != 0x8b || bytes[2] != 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gzip request body: bad header",
        ));
    }
    let flg = bytes[3];
    if flg & 0xe0 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gzip request body: reserved flag bits set",
        ));
    }
    let mut pos = 10;
    if flg & 0x04 != 0 {
        // FEXTRA: two little-endian length bytes, then that many.
        if bytes.len() < pos + 2 {
            return Ok(None);
        }
        let xlen = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        pos += 2;
        if bytes.len() < pos + xlen {
            return Ok(None);
        }
        pos += xlen;
    }
    for bit in [0x08u8, 0x10] {
        // FNAME / FCOMMENT: zero-terminated strings.
        if flg & bit != 0 {
            match bytes[pos..].iter().position(|&b| b == 0) {
                Some(off) => pos += off + 1,
                None => return Ok(None),
            }
        }
    }
    if flg & 0x02 != 0 {
        // FHCRC: two bytes.
        if bytes.len() < pos + 2 {
            return Ok(None);
        }
        pos += 2;
    }
    Ok(Some(pos))
}

impl GzipBodyStream {
    fn new(inner: kunitokotachi::BodyStream) -> Self {
        GzipBodyStream {
            inner,
            decoder: flate2::Decompress::new(false),
            in_buf: Vec::with_capacity(8192),
            in_pos: 0,
            inner_eof: false,
            header_done: false,
            header_partial: false,
            finished: false,
        }
    }
}

impl AsyncRead for GzipBodyStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 || this.finished {
            return Poll::Ready(Ok(()));
        }
        loop {
            // Pull more input when the buffer is drained, or when
            // the gzip header straddles segments and more bytes are
            // needed to complete it (they are appended, not
            // substituted, in that phase).
            let must_read = this.in_pos >= this.in_buf.len() || this.header_partial;
            if must_read && !this.inner_eof {
                let mut chunk = [0u8; 8192];
                let mut rb = ReadBuf::new(&mut chunk);
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let filled = rb.filled();
                        if filled.is_empty() {
                            this.inner_eof = true;
                        } else if this.in_pos >= this.in_buf.len() {
                            this.in_buf.clear();
                            this.in_buf.extend_from_slice(filled);
                            this.in_pos = 0;
                            this.header_partial = false;
                        } else {
                            this.in_buf.extend_from_slice(filled);
                            this.header_partial = false;
                        }
                    }
                }
            }
            if !this.header_done {
                match gzip_header_len(&this.in_buf[this.in_pos..]) {
                    Ok(Some(n)) => {
                        this.in_pos += n;
                        this.header_done = true;
                    }
                    Ok(None) => {
                        if this.inner_eof {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "gzip request body truncated in header",
                            )));
                        }
                        this.header_partial = true;
                        continue; // pull more input
                    }
                    Err(e) => return Poll::Ready(Err(e)),
                }
            }
            let before_in = this.decoder.total_in();
            let before_out = this.decoder.total_out();
            let flush = if this.inner_eof {
                flate2::FlushDecompress::Finish
            } else {
                flate2::FlushDecompress::None
            };
            let input = &this.in_buf[this.in_pos..];
            let status = {
                let out = buf.initialize_unfilled();
                this.decoder.decompress(input, out, flush)
            };
            match status {
                Ok(status) => {
                    let consumed = (this.decoder.total_in() - before_in) as usize;
                    let produced = (this.decoder.total_out() - before_out) as usize;
                    this.in_pos += consumed;
                    buf.advance(produced);
                    if status == flate2::Status::StreamEnd {
                        this.finished = true;
                    }
                    if produced > 0 {
                        return Poll::Ready(Ok(()));
                    }
                    if this.inner_eof {
                        if this.finished {
                            return Poll::Ready(Ok(()));
                        }
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "gzip request body truncated",
                        )));
                    }
                    // No output yet: loop to pull more input.
                }
                Err(e) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("gzip request body: {e}"),
                    )));
                }
            }
        }
    }
}

/// Wrap a git RPC body stream in the decoder its Content-Encoding
/// asks for. Returns the stream to feed to git, or a ready-made
/// error response for an encoding we cannot honour.
fn decode_body_stream(
    req: &Request,
    raw: kunitokotachi::BodyStream,
    service: &str,
    repo_path: &std::path::Path,
) -> Result<Pin<Box<dyn AsyncRead + Send>>, Response> {
    let encoding = req
        .headers
        .get("content-encoding")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if encoding.is_empty() || encoding == "identity" {
        return Ok(Box::pin(raw));
    }
    if encoding == "gzip" || encoding == "x-gzip" {
        return Ok(Box::pin(GzipBodyStream::new(raw)));
    }
    eprintln!(
        "okuninushi: git {service} for {} rejected: unsupported content-encoding '{encoding}'",
        repo_path.display()
    );
    Err(plain(400, "unsupported content-encoding\n"))
}

pub async fn info_refs(state: AppState, req: Request) -> Response {
    let service = match req.query_get("service") {
        Some("git-upload-pack") => "git-upload-pack",
        Some("git-receive-pack") => "git-receive-pack",
        _ => return plain(400, "missing or unknown service\n"),
    };
    let project_key = req.param("project").unwrap_or("").to_string();
    let repo_segment = req.param("repo").unwrap_or("").to_string();
    let write = service == "git-receive-pack";
    let (_user, _project, repo) =
        match runner_read_target(&state, &req, &project_key, &repo_segment) {
            Some(Ok((p, r))) => {
                if write {
                    return plain(403, "runner tokens are read-only\n");
                }
                (None, p, r)
            }
            Some(Err(resp)) => return resp,
            None => match authorize_or_redirect(&state, &req, &project_key, &repo_segment, write) {
                Ok((u, p, r)) => (Some(u), p, r),
                Err(resp) => return resp,
            },
        };
    let repo_path = state.config.repos_dir.join(&repo.disk_path);
    let sub = service.strip_prefix("git-").unwrap();
    let output = std::process::Command::new("git")
        .arg(sub)
        .arg("--stateless-rpc")
        .arg("--advertise-refs")
        .arg(&repo_path)
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let mut body = Vec::new();
            body.extend_from_slice(pkt_line(&format!("# service={service}\n")).as_bytes());
            body.extend_from_slice(b"0000");
            body.extend_from_slice(&out.stdout);
            Response::bytes(200, &format!("application/x-{service}-advertisement"), body)
                .header("cache-control", "no-cache")
        }
        Ok(out) => {
            eprintln!(
                "okuninushi: git {service} --advertise-refs for {} failed ({}): {}",
                repo_path.display(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
            plain(500, "git advertise-refs failed\n")
        }
        Err(e) => {
            eprintln!(
                "okuninushi: git {service} --advertise-refs for {} could not start: {e}",
                repo_path.display()
            );
            plain(500, "git advertise-refs failed\n")
        }
    }
}

pub async fn service_rpc(state: AppState, mut req: Request) -> Response {
    let service = req.param("service").unwrap_or("").to_string();
    let sub = match service.as_str() {
        "git-upload-pack" => "upload-pack",
        "git-receive-pack" => "receive-pack",
        _ => return plain(404, "not found\n"),
    };
    let project_key = req.param("project").unwrap_or("").to_string();
    let repo_segment = req.param("repo").unwrap_or("").to_string();
    let write = service == "git-receive-pack";
    // A CI runner token may clone (upload-pack) but never push; the
    // runner path has no user, and everything below that needs one
    // (AI branch protection, post-push processing) is write-only.
    let (user, project, repo) =
        match runner_read_target(&state, &req, &project_key, &repo_segment) {
            Some(Ok((p, r))) => {
                if write {
                    return plain(403, "runner tokens are read-only\n");
                }
                (None, p, r)
            }
            Some(Err(resp)) => return resp,
            None => match authorize_or_redirect(&state, &req, &project_key, &repo_segment, write) {
                Ok((u, p, r)) => (Some(u), p, r),
                Err(resp) => return resp,
            },
        };
    let repo_path = state.config.repos_dir.join(&repo.disk_path);
    let Some(raw_stream) = req.take_body_stream() else {
        return plain(500, "streaming body unavailable\n");
    };
    // git clients gzip large RPC requests:
    // decode before the branch-protection peek and the stdin pump.
    let mut body_stream = match decode_body_stream(&req, raw_stream, &service, &repo_path) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    // Branch protection. Two independent rule sets share the peek at
    // the receive-pack command section (which sits at the head of
    // the request), and both refuse early, before git is spawned:
    //
    // - AI accounts (DESIGN.md 5.7): AI accounts may push to the
    //   default branch by default; a project admin can disable that
    //   per project (`ai_direct_push_allowed`), and only then is an
    //   AI user restricted to working branches.
    // - Human branch protection: per-repository opt-in
    //   `repo_branch_protection` — no direct pushes to the default
    //   branch and/or no force pushes, for every user.
    //
    // The consumed prefix bytes are replayed into git's stdin when
    // the push is allowed; an unparseable request fails closed.
    let ai_restricted = write
        && user.as_ref().map(|u| u.is_ai).unwrap_or(false)
        && !project.ai_direct_push_allowed;
    let protection = if write {
        match state.db.lock() {
            Ok(conn) => db::branch_protection(&conn, repo.id).unwrap_or_default(),
            Err(_) => return plain(500, "db error\n"),
        }
    } else {
        db::BranchProtection::default()
    };
    let mut prefix: Vec<u8> = Vec::new();
    if ai_restricted || protection.no_direct_push {
        match peek_ref_updates(&mut body_stream).await {
            Ok((bytes, updates)) => {
                if ai_restricted {
                    let protected = format!("refs/heads/{}", repo.default_branch);
                    if updates.iter().any(|u| u.refname == protected) {
                        return plain(
                            403,
                            "AI accounts may not push to the default branch\n",
                        );
                    }
                }
                if let Some(msg) = branch_protection_violation(
                    &updates,
                    &repo.default_branch,
                    &protection,
                ) {
                    return plain(403, &format!("{msg}\n"));
                }
                prefix = bytes;
            }
            Err(()) => {
                return plain(403, "could not verify push targets\n");
            }
        }
    }
    // Snapshot ref tips before a push so the post-push hook can tell
    // which commits are genuinely new.
    let old_tips = if write {
        crate::git_ops::ref_tips(&repo_path)
    } else {
        Vec::new()
    };
    // Force-push protection is delegated to git: with
    // receive.denyNonFastForwards set for this invocation,
    // receive-pack itself refuses non-fast-forward updates (it has
    // the pushed objects; the peek above does not).
    let mut git_cmd = Command::new("git");
    if write && protection.no_force_push {
        git_cmd.arg("-c").arg("receive.denyNonFastForwards=true");
    }
    let mut child = match git_cmd
        .arg(sub)
        .arg("--stateless-rpc")
        .arg(&repo_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return plain(500, "git spawn failed\n"),
    };
    let mut stdin = child.stdin.take().expect("stdin piped");
    let mut stderr = child.stderr.take().expect("stderr piped");
    let stdout = child.stdout.take().expect("stdout piped");

    // Pump the request body into git's stdin (concurrently with reading
    // its stdout, so neither direction can deadlock on a full pipe).
    // For AI pushes, `prefix` holds the command bytes already consumed
    // by the branch-protection peek; replay them first.
    tokio::spawn(async move {
        if !prefix.is_empty() {
            let _ = stdin.write_all(&prefix).await;
        }
        let _ = tokio::io::copy(&mut body_stream, &mut stdin).await;
        let _ = stdin.shutdown().await;
    });
    // Drain stderr and reap the child in the background; failures of the
    // git protocol itself are reported in-band to the git client. After a
    // successful receive-pack, scan the new commits for issue references.
    let post_push = if write {
        // Write access implies the normal auth path, so a user is
        // always present here (runner tokens were refused above).
        user.clone().map(|u| PostPush {
            state: state.clone(),
            project_id: repo.project_id,
            repo_id: repo.id,
            repo_path: repo_path.clone(),
            user: u,
            old_tips,
            sync_dispatch: false,
        })
    } else {
        None
    };
    let fail_ctx = format!("git {service} for {}", repo_path.display());
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        match child.wait().await {
            Ok(status) if status.success() => {
                if let Some(pp) = post_push {
                    pp.process();
                }
            }
            // Every failure lands in the server log with its
            // reason: a silent git is exactly
            // what made the full-clone failure undiagnosable
            // from the server side.
            Ok(status) => {
                let detail = String::from_utf8_lossy(&buf).trim().to_string();
                eprintln!(
                    "okuninushi: {fail_ctx} failed ({status}): {}",
                    if detail.is_empty() {
                        "(no stderr output)"
                    } else {
                        &detail
                    }
                );
            }
            Err(e) => eprintln!("okuninushi: {fail_ctx}: git wait failed: {e}"),
        }
    });

    Response::stream(stdout, None)
        .header("content-type", &format!("application/x-{service}-result"))
        .header("cache-control", "no-cache")
}

// ---------- branch protection peeking (AI default-branch rule and
// the per-repository rules share the receive-pack command section) ----------

/// One ref-update command from a receive-pack request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefUpdate {
    pub old: String,
    pub new: String,
    pub refname: String,
}

const ZERO_SHA: &str = "0000000000000000000000000000000000000000";

/// Decide whether a push violates the repository's direct-push
/// protection. Returns the rejection message, or None
/// when the push may proceed. Applies to every user, AI accounts
/// included (the AI default-branch rule is separate and
/// additional).
///
/// `no_direct_push`: any update of the default branch (including
/// its deletion) is refused — changes land via pull requests,
/// whose merges are server-side and never pass through here.
///
/// The companion rule `no_force_push` is deliberately NOT decided
/// here: fast-forwardness cannot be verified before receive-pack
/// runs, because the new tip's objects arrive in the same request
/// (they do not exist in the repository yet at peek time). It is
/// enforced by git itself instead — both transports spawn
/// receive-pack with `receive.denyNonFastForwards=true` while the
/// rule is on (see `service_rpc` and `ssh::ssh_shell`).
pub(crate) fn branch_protection_violation(
    updates: &[RefUpdate],
    default_branch: &str,
    protection: &db::BranchProtection,
) -> Option<String> {
    if !protection.no_direct_push {
        return None;
    }
    let default_ref = format!("refs/heads/{default_branch}");
    if updates.iter().any(|u| u.refname == default_ref) {
        return Some(
            "direct pushes to the default branch are disabled for this \
             repository; use a pull request"
                .to_string(),
        );
    }
    None
}

/// Read the ref-update command section of a git-receive-pack request
/// (a run of pkt-lines terminated by a flush packet) from the body
/// stream. Returns the raw bytes consumed — the caller replays them
/// into git's stdin — and the ref updates found. Any malformed
/// input is an error so callers can fail closed.
async fn peek_ref_updates<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<(Vec<u8>, Vec<RefUpdate>), ()> {
    use tokio::io::AsyncReadExt;
    let mut raw: Vec<u8> = Vec::new();
    let mut updates: Vec<RefUpdate> = Vec::new();
    loop {
        // pkt-line length prefix: 4 hex digits; "0000" is the flush.
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await.map_err(|_| ())?;
        raw.extend_from_slice(&len_buf);
        let len_str = std::str::from_utf8(&len_buf).map_err(|_| ())?;
        let len = usize::from_str_radix(len_str, 16).map_err(|_| ())?;
        if len == 0 {
            break;
        }
        if len < 4 {
            return Err(());
        }
        let mut payload = vec![0u8; len - 4];
        stream.read_exact(&mut payload).await.map_err(|_| ())?;
        raw.extend_from_slice(&payload);
        // Payload: "<old-sha> <new-sha> <refname>", plus on the first
        // line a NUL byte and the capability list.
        let text = String::from_utf8_lossy(&payload);
        let text = text.split('\0').next().unwrap_or("");
        let mut fields = text.split_whitespace();
        let old = fields.next().ok_or(())?.to_string();
        let new = fields.next().ok_or(())?.to_string();
        match fields.next() {
            Some(r) if r.starts_with("refs/") => updates.push(RefUpdate {
                old,
                new,
                refname: r.to_string(),
            }),
            _ => return Err(()),
        }
        // Safety valve: the command section is small by construction.
        if raw.len() > 1 << 20 {
            return Err(());
        }
    }
    Ok((raw, updates))
}

// ---------- post-push issue linking ----------

/// Context for scanning freshly pushed commits for `Refs #n` / `Closes #n`
/// references (DESIGN.md section 5.1).
struct PostPush {
    state: AppState,
    project_id: i64,
    repo_id: i64,
    repo_path: std::path::PathBuf,
    user: User,
    old_tips: Vec<(String, String)>,
    /// Deliver the repo.push plugin event synchronously instead of
    /// through the background dispatcher (used by the SSH shell,
    /// whose process exits right after the push).
    sync_dispatch: bool,
}

/// Run the post-push processing (issue linking + plugin event) for a
/// completed receive-pack. Shared entry point for the HTTP transport
/// (via the PostPush task above) and the SSH shell (ssh.rs).
pub(crate) fn process_push(
    state: &AppState,
    project_id: i64,
    repo_id: i64,
    repo_path: std::path::PathBuf,
    user: User,
    old_tips: Vec<(String, String)>,
    sync_dispatch: bool,
) {
    PostPush {
        state: state.clone(),
        project_id,
        repo_id,
        repo_path,
        user,
        old_tips,
        sync_dispatch,
    }
    .process();
}

/// One issue reference found in a commit message, optionally
/// with a Gitea-style `@time` suffix.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IssueRef {
    pub number: i64,
    pub closes: bool,
    /// Hours from a `@1.5h`-style suffix, already quantized to the
    /// 0.25h grid of the time-entry rules; None when absent/invalid.
    pub hours: Option<f64>,
    /// Project key of a cross-project reference
    /// (`Refs other#12`): the key sits directly before the `#`
    /// (no whitespace) and the refs/closes keyword directly
    /// precedes the key (whitespace allowed between keyword and
    /// key, but no other word). None for a plain `#n` reference,
    /// which always means the repository's own project.
    pub project_key: Option<String>,
}

/// Find issue references in a commit message. Returns (number, closes)
/// pairs. Keywords are matched case-insensitively and must directly
/// precede the `#n` (whitespace allowed): "Refs #12", "closes #3".
///
/// This tuple form keeps its historical meaning — the *owning*
/// project's references only — because its callers (pull-request
/// creation in `api.rs` / `pulls_web.rs`) link PRs to issues of
/// the PR's own project. Cross-project references
/// (`Refs other#12`) are therefore filtered out here; the
/// post-push / rescan path uses `scan_issue_refs_detailed`,
/// which carries the key.
pub(crate) fn scan_issue_refs(message: &str) -> Vec<(i64, bool)> {
    scan_issue_refs_detailed(message)
        .iter()
        .filter(|r| r.project_key.is_none())
        .map(|r| (r.number, r.closes))
        .collect()
}

/// Whether `word` (already lowercased) is a reference keyword;
/// returns the `closes` flag it carries.
fn reference_keyword(word: &str) -> Option<bool> {
    match word {
        "refs" => Some(false),
        "closes" | "close" => Some(true),
        _ => None,
    }
}

/// The keyword word directly before byte position `pos`: walk back
/// over spaces/tabs, then over ASCII letters, and return the
/// lowercased word plus its `closes` flag when it is a reference
/// keyword.
fn keyword_before(bytes: &[u8], message: &str, pos: usize) -> Option<bool> {
    let mut k = pos;
    while k > 0 && (bytes[k - 1] == b' ' || bytes[k - 1] == b'\t') {
        k -= 1;
    }
    let end = k;
    while k > 0 && bytes[k - 1].is_ascii_alphabetic() {
        k -= 1;
    }
    reference_keyword(&message[k..end].to_ascii_lowercase())
}

/// The full scan: like `scan_issue_refs`, but each reference also
/// carries the hours of a directly following `@<time>` suffix
/// (Gitea's linked-reference time logging, DESIGN.md 5.12) and,
/// for a cross-project reference (`Refs <key>#n` /
/// `Closes <key>#n`), the target project key.
pub(crate) fn scan_issue_refs_detailed(message: &str) -> Vec<IssueRef> {
    let bytes = message.as_bytes();
    let mut out: Vec<IssueRef> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'#' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > i + 1 {
            if let Ok(n) = message[i + 1..j].parse::<i64>() {
                // Token directly attached to the '#' (no whitespace):
                // scanned over the project-key characters
                // (alphanumerics, '-', '_') so an attached keyword
                // in any case ("REFS#5") is recognised as one token;
                // the token only counts as a project key when it
                // satisfies `futsunushi::valid_slug` (lowercase).
                let mut k = i;
                while k > 0
                    && (bytes[k - 1].is_ascii_alphanumeric()
                        || bytes[k - 1] == b'-'
                        || bytes[k - 1] == b'_')
                {
                    k -= 1;
                }
                let attached = &message[k..i];
                let found: Option<(bool, Option<String>)> = if attached.is_empty() {
                    // Plain form: keyword directly before the '#'.
                    keyword_before(bytes, message, i).map(|c| (c, None))
                } else if let Some(closes) =
                    reference_keyword(&attached.to_ascii_lowercase())
                {
                    // "Refs#6" / "closes#3": the attached token IS
                    // the keyword (plain form without whitespace).
                    Some((closes, None))
                } else if crate::futsunushi::valid_slug(attached) {
                    // Cross-project form: the attached token is the
                    // project key, and the keyword must directly
                    // precede the key (whitespace allowed, nothing
                    // else in between).
                    keyword_before(bytes, message, k)
                        .map(|c| (c, Some(attached.to_string())))
                } else {
                    None
                };
                if let Some((closes, project_key)) = found {
                    let entry = IssueRef {
                        number: n,
                        closes,
                        hours: parse_time_suffix(message, j),
                        project_key,
                    };
                    if !out.contains(&entry) {
                        out.push(entry);
                    }
                }
            }
        }
        i = if j > i { j } else { i + 1 };
    }
    out
}

/// Parse a `@<time>` suffix starting at byte `pos` (just after the
/// `#n` digits): optional spaces, `@`, then one or more
/// `<number><unit>` groups with Gitea's units — `m` (1/60h), `h`,
/// `d` (8h), `w` (40h), `mo` (160h) — e.g. `@1.5h`, `@1h30m`. The
/// total is quantized to the 0.25h grid of the time-entry rules
/// (DESIGN.md 5.3) and must land in (0, 999]; anything else yields
/// None (the reference itself still counts, just without time).
fn parse_time_suffix(message: &str, pos: usize) -> Option<f64> {
    let bytes = message.as_bytes();
    let mut i = pos;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'@' {
        return None;
    }
    i += 1;
    let mut total = 0.0f64;
    let mut groups = 0;
    loop {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        // Number: digits with an optional fractional part.
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        if i == start {
            break;
        }
        let value: f64 = message[start..i].parse().ok()?;
        // Unit: "mo" must be tried before "m".
        let rest = &message[i..];
        let (unit_hours, unit_len) = if rest.starts_with("mo") {
            (160.0, 2)
        } else if rest.starts_with('w') {
            (40.0, 1)
        } else if rest.starts_with('d') {
            (8.0, 1)
        } else if rest.starts_with('h') {
            (1.0, 1)
        } else if rest.starts_with('m') {
            (1.0 / 60.0, 1)
        } else {
            return None;
        };
        i += unit_len;
        total += value * unit_hours;
        groups += 1;
    }
    if groups == 0 {
        return None;
    }
    let quantized = (total * 4.0).round() / 4.0;
    if quantized <= 0.0 || quantized > 999.0 {
        return None;
    }
    Some(quantized)
}

/// Resolve a commit author to an Okuninushi user for time-entry
/// attribution: an exact login match on the author name
/// or on the email local part wins, then a display-name match, and
/// finally the pushing user (who at least vouches for the push).
fn resolve_commit_author(
    conn: &db::Connection,
    author_name: &str,
    author_email: &str,
    fallback: &User,
) -> User {
    let users = db::list_users(conn).unwrap_or_default();
    let local_part = author_email.split('@').next().unwrap_or("");
    let by_login = |u: &User| {
        u.login.eq_ignore_ascii_case(author_name)
            || (!local_part.is_empty() && u.login.eq_ignore_ascii_case(local_part))
    };
    if let Some(u) = users.iter().find(|u| by_login(u)) {
        return u.clone();
    }
    if let Some(u) = users.iter().find(|u| u.display_name == author_name) {
        return u.clone();
    }
    fallback.clone()
}

/// Outcome of one `link_scanned_commits` run (post-push scan or a
/// history rescan).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RefsReport {
    /// Commits handed to the scan.
    pub scanned_commits: usize,
    /// Issue <-> commit links that were newly created.
    pub links_added: usize,
    /// Issues actually moved to the "完了" status.
    pub transitions_applied: usize,
    /// Grouped references carrying a `closes` verb whose effect
    /// was withheld because `apply_effects` was false.
    pub transitions_skipped: usize,
    /// Time entries actually recorded (new links only).
    pub time_entries_recorded: usize,
    /// Grouped references carrying an `@time` suffix whose effect
    /// was withheld because `apply_effects` was false.
    pub time_entries_skipped: usize,
    /// Grouped references that carried any side effect (closes
    /// and/or `@time`) withheld because `apply_effects` was false.
    pub effects_skipped: usize,
}

/// Resolve the target project of one scanned reference.
///
/// Returns the target project id, or None when the reference must
/// be skipped silently (unknown project key, or — for a
/// cross-project reference — the actor is not a writable member
/// of the target project). A key naming the repository's own
/// project resolves exactly like a plain reference.
fn resolve_ref_target(
    conn: &db::Connection,
    repo_project_id: i64,
    repo_project_key: Option<&str>,
    project_key: Option<&str>,
    actor: &User,
    project_cache: &mut std::collections::HashMap<String, Option<db::Project>>,
    writable_cache: &mut std::collections::HashMap<i64, bool>,
) -> Option<i64> {
    let key = match project_key {
        None => return Some(repo_project_id),
        Some(key) => key,
    };
    if repo_project_key == Some(key) {
        return Some(repo_project_id);
    }
    let project = match project_cache.get(key) {
        Some(p) => p.clone(),
        None => {
            let p = db::project_by_key(conn, key).ok().flatten();
            project_cache.insert(key.to_string(), p.clone());
            p
        }
    }?;
    if project.id == repo_project_id {
        return Some(repo_project_id);
    }
    // Cross-project linking condition: the actor (the
    // pushing user, the rescan CLI's project owner, or the admin
    // who clicked the rescan button) must be a member of the
    // target project with a writable role (developer or admin;
    // site admins get "admin" from `member_role`, as everywhere).
    let writable = match writable_cache.get(&project.id) {
        Some(w) => *w,
        None => {
            let w = matches!(
                db::member_role(conn, project.id, actor)
                    .ok()
                    .flatten()
                    .as_deref(),
                Some("developer") | Some("admin")
            );
            writable_cache.insert(project.id, w);
            w
        }
    };
    if writable {
        Some(project.id)
    } else {
        None
    }
}

/// Scan `commits` for issue references and link them to issues —
/// the shared core of the post-push processing and the history
/// rescan. References are grouped per commit and per
/// (target project, issue number): `closes` wins if any mention
/// closes, and the first `@time` suffix supplies the hours.
///
/// Idempotency: `link_issue_commit`'s newness is the dedupe key —
/// a time entry is recorded only for a newly created link, so
/// re-scanning never double-records time. A closing transition
/// applies only while the issue is not already in a closed
/// status, so re-scanning an already-closed issue is a no-op.
///
/// With `apply_effects = false` only links are created: closing
/// transitions and `@time` entries are counted as skipped in the
/// report instead of being applied (so a later `--apply-effects`
/// run can still close the issue — but it can never record the
/// `@time` of an already-linked commit). Notifications
/// (`kotoshironushi::issue_changed`) fire only for transitions
/// applied while `state` is present (the push and web paths);
/// the CLI passes None.
pub(crate) fn link_scanned_commits(
    conn: &db::Connection,
    state: Option<&AppState>,
    repo_project_id: i64,
    repo_id: i64,
    actor: &User,
    commits: &[crate::git_ops::CommitDetail],
    apply_effects: bool,
) -> RefsReport {
    let mut report = RefsReport {
        scanned_commits: commits.len(),
        ..RefsReport::default()
    };
    let repo_project_key = db::project_by_id(conn, repo_project_id)
        .ok()
        .flatten()
        .map(|p| p.key);
    let done_status = db::status_by_name(conn, "完了").ok().flatten();
    let mut project_cache: std::collections::HashMap<String, Option<db::Project>> =
        std::collections::HashMap::new();
    let mut writable_cache: std::collections::HashMap<i64, bool> =
        std::collections::HashMap::new();
    for commit in commits {
        // Group the commit's references per (target project,
        // issue), first-seen order.
        let mut order: Vec<(i64, i64)> = Vec::new();
        let mut grouped: std::collections::HashMap<(i64, i64), (bool, Option<f64>)> =
            std::collections::HashMap::new();
        for r in scan_issue_refs_detailed(&commit.message) {
            let Some(target_id) = resolve_ref_target(
                conn,
                repo_project_id,
                repo_project_key.as_deref(),
                r.project_key.as_deref(),
                actor,
                &mut project_cache,
                &mut writable_cache,
            ) else {
                continue;
            };
            let slot = grouped.entry((target_id, r.number)).or_insert_with(|| {
                order.push((target_id, r.number));
                (false, None)
            });
            slot.0 = slot.0 || r.closes;
            if slot.1.is_none() {
                slot.1 = r.hours;
            }
        }
        for (target_id, number) in order {
            let (closes, hours) = grouped[&(target_id, number)];
            let issue = match db::issue_by_number(conn, target_id, number) {
                Ok(Some(i)) => i,
                _ => continue,
            };
            let link_is_new =
                db::link_issue_commit(conn, issue.id, repo_id, &commit.sha).unwrap_or(false);
            if link_is_new {
                report.links_added += 1;
            }
            if !apply_effects {
                if closes {
                    report.transitions_skipped += 1;
                }
                if hours.is_some() {
                    report.time_entries_skipped += 1;
                }
                if closes || hours.is_some() {
                    report.effects_skipped += 1;
                }
                continue;
            }
            // Commit-message time logging (Gitea style): recorded
            // once per (issue, commit) — the link row is the
            // dedupe key, so re-pushing / re-scanning the same
            // commit never double-counts. The entry belongs to
            // the commit's author and is dated on the commit's
            // author date.
            if link_is_new {
                if let Some(hours) = hours {
                    let author = resolve_commit_author(
                        conn,
                        &commit.author_name,
                        &commit.author_email,
                        actor,
                    );
                    let short: String = commit.sha.chars().take(8).collect();
                    if db::create_time_entry(
                        conn,
                        issue.id,
                        author.id,
                        &commit.author_date,
                        hours,
                        "開発",
                        &format!("コミット {} のメッセージから自動記録", short),
                    )
                    .is_ok()
                    {
                        report.time_entries_recorded += 1;
                    }
                }
            }
            if closes {
                if let (Some(done), Ok(Some(current))) = (
                    &done_status,
                    db::status_by_id(conn, issue.status_id),
                ) {
                    if !current.is_closed && current.id != done.id {
                        let short: String = commit.sha.chars().take(8).collect();
                        let _ = db::set_issue_status(conn, issue.id, done.id);
                        let _ = db::add_journal(
                            conn,
                            issue.id,
                            actor.id,
                            Some(&format!(
                                "コミット {} により自動で完了（{}）",
                                short, actor.login
                            )),
                            &format!("ステータス: {} → 完了", current.name),
                        );
                        report.transitions_applied += 1;
                        // Notifications: the assignee hears about
                        // the automatic completion too. Only on
                        // the server paths (push / web rescan),
                        // where a state is available.
                        if let Some(state) = state {
                            let mut after = issue.clone();
                            after.status_id = done.id;
                            crate::kotoshironushi::issue_changed(
                                state, conn, &issue, &after, actor,
                            );
                        }
                    }
                }
            }
        }
    }
    report
}

impl PostPush {
    fn process(self) {
        let new_tips = crate::git_ops::ref_tips(&self.repo_path);
        let old_map: std::collections::HashMap<&str, &str> = self
            .old_tips
            .iter()
            .map(|(r, s)| (r.as_str(), s.as_str()))
            .collect();
        // CI trigger: computed from the
        // ref changes themselves, independent of the issue-linking
        // early return below — a push that links no issues still
        // runs CI. Only changed head refs with a live new tip count
        // (branch deletions have no commit to build).
        for (refname, sha) in &new_tips {
            if old_map.get(refname.as_str()) != Some(&sha.as_str()) {
                crate::hayatama::on_push(
                    &self.state,
                    self.project_id,
                    self.repo_id,
                    &self.repo_path,
                    &self.user,
                    refname,
                    sha,
                );
            }
        }
        // Git maintenance ride-along: throttled per
        // repository and run on a detached thread inside
        // maintenance::maybe_after_push, so the push never waits.
        crate::maintenance::maybe_after_push(&self.state, self.repo_id, self.user.id);
        let mut inclusions: Vec<String> = Vec::new();
        for (refname, sha) in &new_tips {
            if old_map.get(refname.as_str()) != Some(&sha.as_str()) {
                inclusions.push(sha.clone());
            }
        }
        if inclusions.is_empty() {
            return;
        }
        let exclusions: Vec<String> = self.old_tips.iter().map(|(_, s)| s.clone()).collect();
        let detailed = crate::git_ops::log_commits_detailed(
            &self.repo_path,
            &inclusions,
            &exclusions,
            200,
        );
        if detailed.is_empty() {
            return;
        }
        let commits: Vec<(String, String)> = detailed
            .iter()
            .map(|c| (c.sha.clone(), c.message.clone()))
            .collect();
        let conn = match self.state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        // Issue linking proper is shared with the history rescan:
        // a push always applies the side effects (closing
        // transitions and @time entries) and notifies through the
        // live state. The 200-commit cap above is push-only; the
        // rescan walks the whole history.
        let _report = link_scanned_commits(
            &conn,
            Some(&self.state),
            self.project_id,
            self.repo_id,
            &self.user,
            &detailed,
            true,
        );
        // Plugin event (DESIGN.md 5.8): same timing as the issue
        // linking above. `commits` holds the genuinely new commits.
        drop(conn);
        let ev = crate::sarutahiko::Event::push(
            self.project_id,
            self.user.id,
            self.repo_id,
            commits.clone(),
        );
        if self.sync_dispatch {
            crate::sarutahiko::dispatch_now(&self.state, &ev);
        } else {
            crate::sarutahiko::emit(ev);
        }
        // Webhook event: the same push, with the changed
        // ref names attached.
        let changed_refs: Vec<String> = new_tips
            .iter()
            .filter(|(refname, sha)| {
                old_map.get(refname.as_str()) != Some(&sha.as_str())
            })
            .map(|(refname, _)| refname.clone())
            .collect();
        let wev = crate::kotoshironushi_hooks::Event::push(
            self.project_id,
            self.user.id,
            self.repo_id,
            changed_refs,
            commits,
        );
        if self.sync_dispatch {
            crate::kotoshironushi_hooks::dispatch_now(&self.state, &wev);
        } else {
            crate::kotoshironushi_hooks::emit(wev);
        }
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::scan_issue_refs;

    #[test]
    fn refs_and_closes_keywords() {
        assert_eq!(scan_issue_refs("Refs #12"), vec![(12, false)]);
        assert_eq!(scan_issue_refs("closes #3"), vec![(3, true)]);
        assert_eq!(scan_issue_refs("Close #4"), vec![(4, true)]);
        // Case-insensitive, and the space before '#' is optional.
        assert_eq!(scan_issue_refs("REFS #5"), vec![(5, false)]);
        assert_eq!(scan_issue_refs("Refs#6"), vec![(6, false)]);
        // Multiple references in one message.
        assert_eq!(
            scan_issue_refs("Refs #1 and closes #2"),
            vec![(1, false), (2, true)]
        );
        // Works after non-ASCII text too.
        assert_eq!(scan_issue_refs("バグ修正 Refs #8"), vec![(8, false)]);
    }

    #[test]
    fn non_references_are_ignored() {
        // A bare '#n' without a keyword is not a reference.
        assert!(scan_issue_refs("fix the bug #7").is_empty());
        assert!(scan_issue_refs("#12").is_empty());
        // The keyword must be a whole word: "xrefs" does not count.
        assert!(scan_issue_refs("xrefs #9").is_empty());
        // '#' not followed by digits is ignored.
        assert!(scan_issue_refs("Refs #abc").is_empty());
        assert!(scan_issue_refs("no refs at all").is_empty());
    }

    #[test]
    fn duplicates_are_reported_once() {
        assert_eq!(scan_issue_refs("Refs #1 Refs #1"), vec![(1, false)]);
        // Same number with different verbs is a different entry.
        assert_eq!(
            scan_issue_refs("Refs #1, Closes #1"),
            vec![(1, false), (1, true)]
        );
    }

    #[test]
    fn cross_project_refs_carry_the_project_key() {
        use super::scan_issue_refs_detailed;
        let refs = scan_issue_refs_detailed("Refs other#12");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].number, 12);
        assert!(!refs[0].closes);
        assert_eq!(refs[0].project_key.as_deref(), Some("other"));
        // closes, case-insensitive keyword, keys with '-' / '_' / digits.
        let refs = scan_issue_refs_detailed("CLOSES my-proj_2#3");
        assert_eq!(refs.len(), 1);
        assert!(refs[0].closes);
        assert_eq!(refs[0].project_key.as_deref(), Some("my-proj_2"));
        // No space between the keyword and the key is not required:
        // whitespace is allowed there, multiple spaces too.
        let refs = scan_issue_refs_detailed("Refs  other#4");
        assert_eq!(refs[0].project_key.as_deref(), Some("other"));
        // Plain references keep project_key = None.
        let refs = scan_issue_refs_detailed("Refs #5");
        assert_eq!(refs[0].project_key, None);
        // A key naming a project is distinct from the plain form in
        // dedupe, and the same keyed reference is reported once.
        assert_eq!(scan_issue_refs_detailed("Refs other#1 Refs other#1").len(), 1);
        assert_eq!(scan_issue_refs_detailed("Refs #1 Refs other#1").len(), 2);
    }

    #[test]
    fn cross_project_refs_with_time_suffix() {
        use super::scan_issue_refs_detailed;
        let refs = scan_issue_refs_detailed("Closes other#1 @1.5h");
        assert_eq!(refs.len(), 1);
        assert!(refs[0].closes);
        assert_eq!(refs[0].hours, Some(1.5));
        assert_eq!(refs[0].project_key.as_deref(), Some("other"));
        let refs = scan_issue_refs_detailed("Refs other#2 @30m");
        assert_eq!(refs[0].hours, Some(0.5));
    }

    #[test]
    fn cross_project_non_references_are_ignored() {
        use super::scan_issue_refs_detailed;
        // No keyword at all.
        assert!(scan_issue_refs_detailed("other#12").is_empty());
        // The keyword is not adjacent to the key (another word in
        // between): not a cross-project reference.
        assert!(scan_issue_refs_detailed("Refs some other#12").is_empty());
        // The key is not directly attached to the '#' (space before
        // it): neither the keyed nor the plain form matches.
        assert!(scan_issue_refs_detailed("Refs other #12").is_empty());
        // '#' not followed by digits, and a key that is not a valid
        // slug (starts with '-'), are ignored.
        assert!(scan_issue_refs_detailed("Refs other#abc").is_empty());
        assert!(scan_issue_refs_detailed("Refs -other#12").is_empty());
        // The tuple scan keeps its own-project meaning: keyed
        // references are not reported as plain ones (a PR body
        // mentioning another project's issue must not link the
        // same-numbered issue of its own project).
        assert!(scan_issue_refs("Refs other#12").is_empty());
        assert_eq!(scan_issue_refs("Refs #12 Refs other#13"), vec![(12, false)]);
    }

    #[test]
    fn comma_lists_take_only_the_number_after_the_keyword() {
        // Documented limitation: "Refs #1, #2" links #1 only.
        assert_eq!(scan_issue_refs("Refs #1, #2"), vec![(1, false)]);
    }

    #[test]
    fn time_suffix_is_parsed_and_quantized() {
        use super::scan_issue_refs_detailed;
        let hours = |msg: &str| scan_issue_refs_detailed(msg)[0].hours;
        assert_eq!(hours("Closes #1 @1.5h"), Some(1.5));
        assert_eq!(hours("Refs #2 @2h"), Some(2.0));
        assert_eq!(hours("Refs #3 @30m"), Some(0.5));
        assert_eq!(hours("Refs #4 @1h30m"), Some(1.5));
        assert_eq!(hours("Refs #5 @1d"), Some(8.0));
        assert_eq!(hours("Refs #6 @1w"), Some(40.0));
        // No space before the '@' works too.
        assert_eq!(hours("Refs #7@45m"), Some(0.75));
        // Sub-quarter values round to the 0.25h grid (10m -> 0.25h).
        assert_eq!(hours("Refs #8 @10m"), Some(0.25));
        // The plain scan keeps working and ignores the suffix.
        assert_eq!(scan_issue_refs("Closes #1 @1.5h"), vec![(1, true)]);
    }

    #[test]
    fn invalid_time_suffixes_are_ignored() {
        use super::scan_issue_refs_detailed;
        let hours = |msg: &str| scan_issue_refs_detailed(msg)[0].hours;
        assert_eq!(hours("Refs #1"), None);
        assert_eq!(hours("Refs #1 @0h"), None);
        assert_eq!(hours("Refs #1 @h"), None);
        assert_eq!(hours("Refs #1 @1x"), None);
        assert_eq!(hours("Refs #1 @2000h"), None);
        // An email address in the message is not a time suffix.
        assert_eq!(hours("Refs #1 by a@example.com"), None);
    }

    #[test]
    fn branch_protection_direct_push_rules() {
        use super::{branch_protection_violation, RefUpdate, ZERO_SHA};
        use crate::db::BranchProtection;
        let upd = |old: &str, new: &str, r: &str| RefUpdate {
            old: old.to_string(),
            new: new.to_string(),
            refname: r.to_string(),
        };
        let some_sha = "a".repeat(40);
        let other_sha = "b".repeat(40);
        let off = BranchProtection::default();
        assert_eq!(
            branch_protection_violation(
                &[upd(&some_sha, &other_sha, "refs/heads/main")],
                "main",
                &off
            ),
            None
        );
        let direct = BranchProtection {
            no_direct_push: true,
            no_force_push: false,
        };
        // Any update of the default branch is refused, deletion too.
        assert!(branch_protection_violation(
            &[upd(&some_sha, &other_sha, "refs/heads/main")],
            "main",
            &direct
        )
        .is_some());
        assert!(branch_protection_violation(
            &[upd(&some_sha, ZERO_SHA, "refs/heads/main")],
            "main",
            &direct
        )
        .is_some());
        // Other branches are untouched by the direct-push rule.
        assert_eq!(
            branch_protection_violation(
                &[upd(&some_sha, &other_sha, "refs/heads/feat")],
                "main",
                &direct
            ),
            None
        );
        // Force-only protection is not decided by the peek (it is
        // delegated to git's receive.denyNonFastForwards), so the
        // decision function stays silent for it.
        let force_only = BranchProtection {
            no_direct_push: false,
            no_force_push: true,
        };
        assert_eq!(
            branch_protection_violation(
                &[upd(&some_sha, &other_sha, "refs/heads/main")],
                "main",
                &force_only
            ),
            None
        );
    }
}
