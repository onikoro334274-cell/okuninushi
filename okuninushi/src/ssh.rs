//! Git over SSH (DESIGN.md section 5.1).
//!
//! The SSH protocol itself — cryptography, key exchange, channel
//! handling — is deliberately NOT implemented here, for the same
//! reason TLS is left to rustls: hand-rolled crypto is how servers
//! get compromised. Instead, Okuninushi delegates the transport to the
//! system OpenSSH daemon, the same way it delegates the git protocol
//! to the git CLI:
//!
//!   * sshd is configured with a dedicated `git` system user whose
//!     AuthorizedKeysCommand runs `okuninushi ssh-authorized-keys`. That
//!     subcommand prints every registered key from the database,
//!     each line carrying a forced command
//!     `okuninushi ssh-shell <login>` that binds the key to its Okuninushi
//!     user (plus no-port-forwarding / no-pty restrictions).
//!   * sshd then executes the forced command instead of whatever the
//!     client asked for. `ssh-shell` reads the client's original
//!     request from SSH_ORIGINAL_COMMAND, accepts only
//!     `git-upload-pack '<key>/<repo>.git'` and
//!     `git-receive-pack '<key>/<repo>.git'`, and applies exactly
//!     the same authorization as the HTTP transport (project member;
//!     push requires admin/developer; the per-project AI
//!     default-branch protection applies to receive-pack too).
//!   * The git subprocess inherits stdio, so the pack protocol flows
//!     through untouched. After a successful receive-pack, the same
//!     post-push processing as HTTP runs (issue linking from
//!     `Refs #n` / `Closes #n`, repo.push plugin event) — delivered
//!     synchronously, because this process exits right after.
//!
//! Setup (sshd_config) is documented in README.md ("Git over SSH").

use base64::Engine;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::process::Stdio;

use crate::db;
use crate::git_http;
use crate::git_ops;
use crate::AppState;

// ---------- public key handling ----------

/// Key types accepted on the settings page.
const KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// Parse an OpenSSH one-line public key ("<type> <base64> [comment]").
/// Returns the normalized "type base64" pair (comment dropped) if the
/// type is known and the blob base64-decodes and itself starts with
/// the type string, as genuine OpenSSH key blobs do.
pub fn parse_public_key(text: &str) -> Option<String> {
    let mut parts = text.split_whitespace();
    let ty = parts.next()?;
    if !KEY_TYPES.contains(&ty) {
        return None;
    }
    let blob_b64 = parts.next()?;
    let blob = base64::engine::general_purpose::STANDARD
        .decode(blob_b64)
        .ok()?;
    // The blob is a sequence of SSH strings; the first one is the
    // key type. Verify it matches the claimed type.
    if blob.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    if blob.len() < 4 + len || &blob[4..4 + len] != ty.as_bytes() {
        return None;
    }
    Some(format!("{ty} {blob_b64}"))
}

/// OpenSSH-style fingerprint ("SHA256:<base64, unpadded>") of a
/// stored public key line.
pub fn key_fingerprint(public_key: &str) -> Option<String> {
    let blob_b64 = public_key.split_whitespace().nth(1)?;
    let blob = base64::engine::general_purpose::STANDARD
        .decode(blob_b64)
        .ok()?;
    let mut hasher = Sha256::new();
    hasher.update(&blob);
    let digest = hasher.finalize();
    let b64 = base64::engine::general_purpose::STANDARD.encode(digest);
    Some(format!("SHA256:{}", b64.trim_end_matches('=')))
}

// ---------- subcommand: ssh-authorized-keys ----------

/// Print the authorized_keys content for sshd's
/// AuthorizedKeysCommand: one line per registered key, each bound to
/// its owner through a forced `ssh-shell` command.
pub fn authorized_keys(state: &AppState) -> Result<String, String> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\""))
        .unwrap_or_else(|_| "okuninushi".to_string());
    let conn = state.db.lock().map_err(|_| "db lock failed".to_string())?;
    let keys = db::all_ssh_keys_with_login(&conn).map_err(|e| e.to_string())?;
    let mut out = String::new();
    for (login, key) in keys {
        // Keys of disabled accounts are not offered to
        // sshd at all, so a disabled user cannot git over SSH.
        if !db::user_is_active(&conn, key.user_id).unwrap_or(false) {
            continue;
        }
        out.push_str(&format!(
            "command=\"{exe} ssh-shell {login}\",no-port-forwarding,\
             no-agent-forwarding,no-X11-forwarding,no-pty {}\n",
            key.public_key
        ));
    }
    Ok(out)
}

// ---------- subcommand: ssh-shell ----------

/// Parse SSH_ORIGINAL_COMMAND. Accepts exactly
/// `git-upload-pack '<path>'` / `git-receive-pack '<path>'`
/// (quotes optional). Returns (write, path).
fn parse_original_command(raw: &str) -> Option<(bool, String)> {
    let mut tokens = split_command(raw);
    if tokens.len() != 2 {
        return None;
    }
    let path = tokens.pop()?;
    let write = match tokens[0].as_str() {
        "git-upload-pack" => false,
        "git-receive-pack" => true,
        _ => return None,
    };
    Some((write, path))
}

/// Split a command line on whitespace, treating single- and
/// double-quoted spans as one token (quotes removed). SSH clients
/// send the git command with the path single-quoted.
fn split_command(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    for c in raw.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    has_token = true;
                }
                c if c.is_whitespace() => {
                    if has_token || !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                        has_token = false;
                    }
                }
                c => cur.push(c),
            },
        }
    }
    if has_token || !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Split "<project>/<repo>.git" (leading slash optional) into
/// (project key, repository name). Both segments must be valid
/// slugs, matching how projects and repositories are created.
fn parse_repo_path(path: &str) -> Option<(String, String)> {
    let trimmed = path.trim().trim_start_matches('/');
    let name = trimmed.strip_suffix(".git")?;
    let (key, repo) = name.split_once('/')?;
    if repo.contains('/') {
        return None;
    }
    if !crate::futsunushi::valid_slug(key) || !crate::futsunushi::valid_slug(repo) {
        return None;
    }
    Some((key.to_string(), repo.to_string()))
}

/// Read the ref-update command section of a receive-pack request
/// from stdin (synchronous twin of the HTTP peek in git_http.rs).
/// Returns the consumed bytes — replayed into git's stdin — and the
/// destination ref names. Malformed input is an error (fail closed).
fn peek_ref_updates_sync(
    input: &mut impl Read,
) -> Result<(Vec<u8>, Vec<crate::git_http::RefUpdate>), ()> {
    let mut raw: Vec<u8> = Vec::new();
    let mut updates: Vec<crate::git_http::RefUpdate> = Vec::new();
    loop {
        let mut len_buf = [0u8; 4];
        input.read_exact(&mut len_buf).map_err(|_| ())?;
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
        input.read_exact(&mut payload).map_err(|_| ())?;
        raw.extend_from_slice(&payload);
        let text = String::from_utf8_lossy(&payload);
        let text = text.split('\0').next().unwrap_or("");
        let mut fields = text.split_whitespace();
        let old = fields.next().ok_or(())?.to_string();
        let new = fields.next().ok_or(())?.to_string();
        match fields.next() {
            Some(r) if r.starts_with("refs/") => updates.push(crate::git_http::RefUpdate {
                old,
                new,
                refname: r.to_string(),
            }),
            _ => return Err(()),
        }
        if raw.len() > 1 << 20 {
            return Err(());
        }
    }
    Ok((raw, updates))
}

fn deny(msg: &str) -> i32 {
    eprintln!("okuninushi: ssh: {msg}");
    1
}

/// The forced command sshd runs for an authenticated key. `login` is
/// the Okuninushi user the key belongs to (baked into the authorized_keys
/// line by `ssh-authorized-keys`). Returns the process exit code.
pub fn ssh_shell(state: &AppState, login: &str) -> i32 {
    let raw_cmd = match std::env::var("SSH_ORIGINAL_COMMAND") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return deny("SSH_ORIGINAL_COMMAND is not set"),
    };
    let (write, path) = match parse_original_command(&raw_cmd) {
        Some(v) => v,
        None => return deny(&format!("unsupported command: {raw_cmd}")),
    };
    let (project_key, repo_name) = match parse_repo_path(&path) {
        Some(v) => v,
        None => return deny(&format!("unsupported repository path: {path}")),
    };
    // Same authorization as the HTTP transport (git_http::authorize):
    // project members only, and receive-pack needs admin/developer.
    let (user, project, repo) = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return deny("db lock failed"),
        };
        let user = match db::user_by_login(&conn, login) {
            Ok(Some(u)) => u,
            _ => return deny(&format!("unknown user: {login}")),
        };
        if !db::user_is_active(&conn, user.id).unwrap_or(false) {
            return deny(&format!("account disabled: {login}"));
        }
        db::set_journal_actor(&conn, &user);
        let project = match db::project_by_key(&conn, &project_key) {
            Ok(Some(p)) => p,
            _ => return deny(&format!("unknown project: {project_key}")),
        };
        let role = match db::member_role(&conn, project.id, &user) {
            Ok(Some(r)) => r,
            _ => return deny("not a project member"),
        };
        if write && role != "admin" && role != "developer" {
            return deny("write access denied");
        }
        let repo = match db::repo_by_name(&conn, project.id, &repo_name) {
            Ok(Some(r)) => r,
            _ => {
                // SSH cannot redirect, but when
                // the repository moved and the caller belongs to
                // the destination project, say where it went
                // instead of a bare "unknown".
                if let Ok(Some(dest_key)) =
                    db::repo_redirect_target(&conn, &project_key, &repo_name)
                {
                    if let Ok(Some(dest)) = db::project_by_key(&conn, &dest_key) {
                        if matches!(
                            db::member_role(&conn, dest.id, &user),
                            Ok(Some(_))
                        ) {
                            return deny(&format!(
                                "repository moved: use /{dest_key}/{repo_name}.git"
                            ));
                        }
                    }
                }
                return deny(&format!("unknown repository: {repo_name}"));
            }
        };
        (user, project, repo)
    };
    let disk = state.config.repos_dir.join(&repo.disk_path);
    let old_tips = if write { git_ops::ref_tips(&disk) } else { Vec::new() };

    // Branch protection, same rules as the HTTP transport: the AI
    // default-branch rule (DESIGN.md 5.7, only when the project
    // admin disabled direct AI pushes) and the per-repository human rules
    // (per-repository opt-in). The peek fails closed.
    let ai_restricted = write && user.is_ai && !project.ai_direct_push_allowed;
    let protection = if write {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return deny("db lock failed"),
        };
        db::branch_protection(&conn, repo.id).unwrap_or_default()
    } else {
        db::BranchProtection::default()
    };
    let mut prefix: Vec<u8> = Vec::new();
    let mut stdin = std::io::stdin();
    if ai_restricted || protection.no_direct_push {
        match peek_ref_updates_sync(&mut stdin) {
            Ok((bytes, updates)) => {
                if ai_restricted {
                    let protected = format!("refs/heads/{}", repo.default_branch);
                    if updates.iter().any(|u| u.refname == protected) {
                        return deny("AI accounts may not push to the default branch");
                    }
                }
                if let Some(msg) = crate::git_http::branch_protection_violation(
                    &updates,
                    &repo.default_branch,
                    &protection,
                ) {
                    return deny(&msg);
                }
                prefix = bytes;
            }
            Err(()) => return deny("could not verify push targets"),
        }
    }

    let sub = if write { "receive-pack" } else { "upload-pack" };
    let mut cmd = std::process::Command::new("git");
    // Force-push protection, delegated to git exactly
    // like the HTTP transport.
    if write && protection.no_force_push {
        cmd.arg("-c").arg("receive.denyNonFastForwards=true");
    }
    cmd.arg(sub).arg(&disk).stderr(Stdio::inherit());
    if prefix.is_empty() {
        cmd.stdin(Stdio::inherit());
    } else {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::inherit());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return deny(&format!("git spawn failed: {e}")),
    };
    if !prefix.is_empty() {
        // Replay the peeked command bytes, then the rest of stdin.
        let mut child_stdin = child.stdin.take().expect("stdin piped");
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = child_stdin.write_all(&prefix);
            let _ = std::io::copy(&mut std::io::stdin(), &mut child_stdin);
        });
    }
    let status = match child.wait() {
        Ok(s) => s,
        Err(e) => return deny(&format!("git wait failed: {e}")),
    };
    if write && status.success() {
        git_http::process_push(
            state,
            project.id,
            repo.id,
            disk,
            user,
            old_tips,
            true,
        );
    }
    status.code().unwrap_or(1)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_original_commands() {
        assert_eq!(
            parse_original_command("git-upload-pack '/demo/app.git'"),
            Some((false, "/demo/app.git".to_string()))
        );
        assert_eq!(
            parse_original_command("git-receive-pack '/demo/app.git'"),
            Some((true, "/demo/app.git".to_string()))
        );
        assert_eq!(
            parse_original_command("git-upload-pack /demo/app.git"),
            Some((false, "/demo/app.git".to_string()))
        );
        // Anything else is refused: shells, extra args, other tools.
        assert_eq!(parse_original_command("bash"), None);
        assert_eq!(parse_original_command("git-upload-pack"), None);
        assert_eq!(
            parse_original_command("git-upload-pack '/a/b.git' extra"),
            None
        );
        assert_eq!(parse_original_command("scp -t /tmp"), None);
    }

    #[test]
    fn parses_repo_paths() {
        assert_eq!(
            parse_repo_path("/demo/app.git"),
            Some(("demo".to_string(), "app".to_string()))
        );
        assert_eq!(
            parse_repo_path("demo/app.git"),
            Some(("demo".to_string(), "app".to_string()))
        );
        assert_eq!(parse_repo_path("/demo/app"), None);
        assert_eq!(parse_repo_path("/demo/a/b.git"), None);
        assert_eq!(parse_repo_path("/Demo/app.git"), None);
        assert_eq!(parse_repo_path("/demo/../app.git"), None);
    }

    #[test]
    fn validates_public_keys() {
        // A real ed25519 key blob: string "ssh-ed25519" + 32-byte key.
        let mut blob = Vec::new();
        blob.extend_from_slice(&11u32.to_be_bytes());
        blob.extend_from_slice(b"ssh-ed25519");
        blob.extend_from_slice(&32u32.to_be_bytes());
        blob.extend_from_slice(&[7u8; 32]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&blob);
        let line = format!("ssh-ed25519 {b64} user@example");
        assert_eq!(parse_public_key(&line), Some(format!("ssh-ed25519 {b64}")));
        // Fingerprint is the OpenSSH SHA256 form.
        let fp = key_fingerprint(&line).unwrap();
        assert!(fp.starts_with("SHA256:"));
        assert!(!fp.contains('='));
        // Type mismatch between the line and the blob is refused.
        let bad = format!("ssh-rsa {b64}");
        assert_eq!(parse_public_key(&bad), None);
        // Garbage is refused.
        assert_eq!(parse_public_key("hello world"), None);
        assert_eq!(parse_public_key("ssh-ed25519 !!!"), None);
    }

    #[test]
    fn peeks_ref_updates() {
        fn pkt(payload: &str) -> Vec<u8> {
            format!("{:04x}{}", payload.len() + 4, payload).into_bytes()
        }
        let zero = "0".repeat(40);
        let one = "1".repeat(40);
        let mut stream = Vec::new();
        stream.extend(pkt(&format!("{zero} {one} refs/heads/main\0caps")));
        stream.extend(pkt(&format!("{zero} {one} refs/heads/feat")));
        stream.extend(b"0000");
        stream.extend(b"PACKDATA");
        let (raw, updates) = peek_ref_updates_sync(&mut &stream[..]).unwrap();
        let refs: Vec<&str> = updates.iter().map(|u| u.refname.as_str()).collect();
        assert_eq!(refs, vec!["refs/heads/main", "refs/heads/feat"]);
        assert_eq!(updates[0].old, zero);
        assert_eq!(updates[0].new, one);
        // The flush packet is consumed, the pack data is not.
        assert_eq!(raw.len(), stream.len() - 8);
        // Malformed input fails closed.
        assert!(peek_ref_updates_sync(&mut &b"zzzz"[..]).is_err());
        assert!(peek_ref_updates_sync(&mut &b"0004"[..]).is_err());
    }
}
