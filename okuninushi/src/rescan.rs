//! `okuninushi rescan-refs <project-key>/<repo-name> [--apply-effects]`:
//! re-scan a repository's whole history and link commits to issues
//! (the scanning core is
//! `git_http::link_scanned_commits`, shared with the post-push
//! path).
//!
//! Unlike the post-push scan (new commits only, capped at 200),
//! the rescan walks *all* commits reachable from every ref tip.
//! By default it only creates issue <-> commit links: closing
//! transitions (`Closes ...`) and `@time` entries are counted as
//! skipped, not applied. `--apply-effects` applies them too.
//!
//! Idempotency: a time entry is recorded only when a link is
//! newly created, so a rescan never double-records time — and a
//! plain (link-only) rescan followed by an `--apply-effects` run
//! can still close issues, but can no longer record the `@time`
//! of commits that were already linked by the first run. To keep
//! the `@time` entries, pass `--apply-effects` from the start.
//!
//! The actor is the repository project's owner. Cross-project
//! references (`Refs <key>#n`) follow the usual condition: the
//! actor must be a writable member (developer / admin) of the
//! target project, otherwise the reference is skipped silently.
//!
//! Like `backup restore`, the command refuses to run while a
//! server is live on the data directory (the server owns the
//! database lock semantics; two writers would race the linking).

use crate::db;
use crate::git_http;
use crate::git_ops;
use crate::ukemochi::{lock_state, LockState};
use crate::{AppState, Config};

const USAGE: &str =
    "usage: okuninushi rescan-refs <project-key>/<repo-name> [--apply-effects]";

pub fn run_cli(args: &[String], config: &Config) -> Result<(), String> {
    let mut positional: Vec<String> = Vec::new();
    let mut apply_effects = false;
    for a in args {
        match a.as_str() {
            "--apply-effects" => apply_effects = true,
            other if other.starts_with("--") => {
                return Err(format!("unknown option '{other}'\n{USAGE}"));
            }
            _ => positional.push(a.clone()),
        }
    }
    if positional.len() != 1 {
        return Err(USAGE.to_string());
    }
    let (key, repo_name) = positional[0]
        .split_once('/')
        .filter(|(k, r)| !k.is_empty() && !r.is_empty() && !r.contains('/'))
        .ok_or_else(|| USAGE.to_string())?;

    // Refuse against a live server (same rule as `backup restore`).
    match lock_state(&config.data_dir) {
        LockState::Live(pid) => {
            return Err(format!(
                "a server (pid {pid}) appears to be running on data directory {}; \
                 stop it before running `rescan-refs`",
                config.data_dir.display()
            ));
        }
        LockState::Unverifiable => {
            return Err(format!(
                "data directory {} has a lock file whose owner cannot be verified \
                 as stopped; if no server is running on it, remove the lock file \
                 and retry",
                config.data_dir.display()
            ));
        }
        LockState::Absent | LockState::Stale => {}
    }

    let state = AppState::new(config.clone())?;
    let conn = state
        .db
        .lock()
        .map_err(|_| "database lock poisoned".to_string())?;
    let project = db::project_by_key(&conn, key)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("project '{key}' not found"))?;
    let repo = db::repo_by_name(&conn, project.id, repo_name)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("repository '{key}/{repo_name}' not found"))?;
    // The actor is the project's owner.
    let owner = db::user_by_id(&conn, project.owner_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("project owner (id {}) not found", project.owner_id))?;

    let repo_path = config.repos_dir.join(&repo.disk_path);
    let inclusions: Vec<String> = git_ops::ref_tips(&repo_path)
        .into_iter()
        .map(|(_, sha)| sha)
        .collect();
    let commits = git_ops::log_commits_detailed_all(&repo_path, &inclusions, &[]);
    let report = git_http::link_scanned_commits(
        &conn,
        None,
        project.id,
        repo.id,
        &owner,
        &commits,
        apply_effects,
    );
    drop(conn);

    println!(
        "okuninushi: rescan-refs {key}/{repo_name} (actor: {}, apply-effects: {})",
        owner.login,
        if apply_effects { "yes" } else { "no" }
    );
    println!("scanned commits: {}", report.scanned_commits);
    println!("links added: {}", report.links_added);
    println!("transitions applied: {}", report.transitions_applied);
    println!("transitions skipped: {}", report.transitions_skipped);
    println!("time entries recorded: {}", report.time_entries_recorded);
    println!("time entries skipped: {}", report.time_entries_skipped);
    println!(
        "note: time entries are recorded only for newly created links, \
         so re-running never duplicates them; to keep a commit's @time, \
         run with --apply-effects before its link exists"
    );
    Ok(())
}
