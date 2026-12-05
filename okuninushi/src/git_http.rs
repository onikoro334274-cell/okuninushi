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
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
fn runner_read_target(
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

/// Resolve project + repository and check the caller's role.
/// `write` = receive-pack (needs admin/developer), otherwise any member.
fn authorize(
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
            None => match authorize(&state, &req, &project_key, &repo_segment, write) {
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
        _ => plain(500, "git advertise-refs failed\n"),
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
            None => match authorize(&state, &req, &project_key, &repo_segment, write) {
                Ok((u, p, r)) => (Some(u), p, r),
                Err(resp) => return resp,
            },
        };
    let Some(mut body_stream) = req.take_body_stream() else {
        return plain(500, "streaming body unavailable\n");
    };
    let repo_path = state.config.repos_dir.join(&repo.disk_path);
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
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        match child.wait().await {
            Ok(status) if status.success() => {
                if let Some(pp) = post_push {
                    pp.process();
                }
            }
            Ok(status) if !buf.is_empty() => {
                eprintln!(
                    "okuninushi: git subprocess failed ({status}): {}",
                    String::from_utf8_lossy(&buf).trim()
                );
            }
            Ok(_) => {}
            Err(e) => eprintln!("okuninushi: git wait failed: {e}"),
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
async fn peek_ref_updates(
    stream: &mut kunitokotachi::BodyStream,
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
}

/// Find issue references in a commit message. Returns (number, closes)
/// pairs. Keywords are matched case-insensitively and must directly
/// precede the `#n` (whitespace allowed): "Refs #12", "closes #3".
pub(crate) fn scan_issue_refs(message: &str) -> Vec<(i64, bool)> {
    scan_issue_refs_detailed(message)
        .iter()
        .map(|r| (r.number, r.closes))
        .collect()
}

/// The full scan: like `scan_issue_refs`, but each reference also
/// carries the hours of a directly following `@<time>` suffix
/// (Gitea's linked-reference time logging, DESIGN.md 5.12).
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
                // Walk back over spaces/tabs, then over the keyword letters.
                let mut k = i;
                while k > 0 && (bytes[k - 1] == b' ' || bytes[k - 1] == b'\t') {
                    k -= 1;
                }
                let end = k;
                while k > 0 && bytes[k - 1].is_ascii_alphabetic() {
                    k -= 1;
                }
                let word = message[k..end].to_ascii_lowercase();
                let closes = match word.as_str() {
                    "refs" => Some(false),
                    "closes" | "close" => Some(true),
                    _ => None,
                };
                if let Some(closes) = closes {
                    let entry = IssueRef {
                        number: n,
                        closes,
                        hours: parse_time_suffix(message, j),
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
        let done_status = db::status_by_name(&conn, "完了").ok().flatten();
        for commit in &detailed {
            // Group the commit's references per issue (first-seen
            // order): `closes` wins if any mention closes, and the
            // first `@time` suffix supplies the hours.
            let mut order: Vec<i64> = Vec::new();
            let mut grouped: std::collections::HashMap<i64, (bool, Option<f64>)> =
                std::collections::HashMap::new();
            for r in scan_issue_refs_detailed(&commit.message) {
                let slot = grouped.entry(r.number).or_insert_with(|| {
                    order.push(r.number);
                    (false, None)
                });
                slot.0 = slot.0 || r.closes;
                if slot.1.is_none() {
                    slot.1 = r.hours;
                }
            }
            for number in order {
                let (closes, hours) = grouped[&number];
                let issue = match db::issue_by_number(&conn, self.project_id, number) {
                    Ok(Some(i)) => i,
                    _ => continue,
                };
                let link_is_new =
                    db::link_issue_commit(&conn, issue.id, self.repo_id, &commit.sha)
                        .unwrap_or(false);
                // Commit-message time logging (Gitea
                // style): recorded once per (issue, commit) — the
                // link row is the dedupe key, so re-pushing the same
                // commit (another branch, a re-created branch) never
                // double-counts. The entry belongs to the commit's
                // author and is dated on the commit's author date.
                if link_is_new {
                    if let Some(hours) = hours {
                        let author = resolve_commit_author(
                            &conn,
                            &commit.author_name,
                            &commit.author_email,
                            &self.user,
                        );
                        let short: String = commit.sha.chars().take(8).collect();
                        let _ = db::create_time_entry(
                            &conn,
                            issue.id,
                            author.id,
                            &commit.author_date,
                            hours,
                            "開発",
                            &format!("コミット {} のメッセージから自動記録", short),
                        );
                    }
                }
                if closes {
                    if let (Some(done), Ok(Some(current))) = (
                        &done_status,
                        db::status_by_id(&conn, issue.status_id),
                    ) {
                        if !current.is_closed && current.id != done.id {
                            let short: String = commit.sha.chars().take(8).collect();
                            let _ = db::set_issue_status(&conn, issue.id, done.id);
                            let _ = db::add_journal(
                                &conn,
                                issue.id,
                                self.user.id,
                                Some(&format!(
                                    "コミット {} により自動で完了（{}）",
                                    short, self.user.login
                                )),
                                &format!("ステータス: {} → 完了", current.name),
                            );
                            // Notifications: the
                            // assignee hears about the automatic
                            // completion too.
                            let mut after = issue.clone();
                            after.status_id = done.id;
                            crate::kotoshironushi::issue_changed(
                                &self.state,
                                &conn,
                                &issue,
                                &after,
                                &self.user,
                            );
                        }
                    }
                }
            }
        }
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
