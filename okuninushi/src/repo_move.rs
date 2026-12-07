//! `okuninushi repo-move <source-key>/<repo-name> <dest-key>`: move a
//! repository to another project (DESIGN v2.38).
//!
//! What moves with the repository (see `db::move_repository` for the
//! full schema survey):
//! - the on-disk bare repository directory
//!   (`<repos>/<source-key>/<name>.git` -> `<repos>/<dest-key>/<name>.git`)
//!   and the `repositories` row (`project_id` + `disk_path`);
//! - `ci_pipelines.project_id` for this repository's pipelines (that
//!   table carries both `project_id` and `repo_id`);
//! - everything keyed by the repository rowid follows automatically:
//!   pull requests, issue commit links, branch protection, merge
//!   rules, CI repo settings, blob comments and maintenance log rows.
//!
//! What does NOT move (project-level rows stay with the source
//! project): CI variables, webhooks, project plugins, automation
//! settings and runner project scopes.
//!
//! The command refuses to run while a server holds the data
//! directory (the same lock discipline as `backup restore`): the
//! on-disk directory is renamed, so a live server must not be
//! serving it. All preconditions are checked before anything
//! changes; the disk rename happens first and the database update
//! runs as one Omoikane batch — when the database update fails, the
//! directory is renamed back, so no half-moved state remains.

use std::fs;
use std::path::PathBuf;

use crate::db;
use crate::ukemochi::{lock_state, LockState, LOCK_FILE};
use crate::{AppState, Config};

const USAGE: &str = "\
usage: okuninushi repo-move <source-key>/<repo-name> <dest-key>

Move a repository (its bare directory on disk and its database row)
from one project to another. The server must be stopped.

  pull requests, issue commit links, branch protection, merge rules
  and CI settings keyed by the repository follow automatically;
  ci_pipelines rows are re-pointed at the destination project.
  CI variables, webhooks and other project-level settings stay with
  the source project. The move is recorded, so the old project URL
  guides members of the destination project to the new address.";

pub fn run_cli(args: &[String], config: &Config) -> Result<(), String> {
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    if args.len() != 2 {
        return Err(USAGE.to_string());
    }
    let source = args[0].trim();
    let dest_key = args[1].trim();
    let Some((src_key, repo_name)) = source.split_once('/') else {
        return Err(format!(
            "invalid source '{source}' (expected <source-key>/<repo-name>)\n{USAGE}"
        ));
    };
    if src_key.is_empty()
        || repo_name.is_empty()
        || repo_name.contains('/')
        || dest_key.is_empty()
        || dest_key.contains('/')
        || dest_key.contains(char::is_whitespace)
        || src_key.contains(char::is_whitespace)
        || repo_name.contains(char::is_whitespace)
    {
        return Err(format!(
            "invalid source '{source}' or destination '{dest_key}'\n{USAGE}"
        ));
    }

    // The on-disk directory is renamed below, so a live server must
    // not be serving this data directory (backup restore discipline).
    match lock_state(&config.data_dir) {
        LockState::Absent | LockState::Stale => {}
        LockState::Live(pid) => {
            return Err(format!(
                "a server (pid {pid}) appears to be running on data directory {}; \
                 stop it before running `repo-move`, because the repository \
                 directory is moved on disk",
                config.data_dir.display()
            ));
        }
        LockState::Unverifiable => {
            return Err(format!(
                "data directory {} has a lock file ({LOCK_FILE}) whose owner cannot be \
                 verified as stopped; if no server is running on it, remove the lock \
                 file and retry",
                config.data_dir.display()
            ));
        }
    }

    let state = AppState::new(config.clone())?;
    let conn = state.db.lock().unwrap();

    // ---- preconditions: check everything before changing anything ----
    let src_project = db::project_by_key(&conn, src_key)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("source project '{src_key}' not found"))?;
    let repo = db::repo_by_name(&conn, src_project.id, repo_name)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("repository '{src_key}/{repo_name}' not found"))?;
    let dest_project = db::project_by_key(&conn, dest_key)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("destination project '{dest_key}' not found"))?;
    if dest_project.id == src_project.id {
        return Err(format!(
            "source and destination project are the same ('{src_key}')"
        ));
    }
    if db::repo_by_name(&conn, dest_project.id, repo_name)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err(format!(
            "destination project '{dest_key}' already has a repository named '{repo_name}'"
        ));
    }
    let new_disk_rel = format!("{dest_key}/{repo_name}.git");
    let src_abs: PathBuf = config.repos_dir.join(&repo.disk_path);
    let dest_abs: PathBuf = config.repos_dir.join(&new_disk_rel);
    if !src_abs.is_dir() {
        return Err(format!(
            "repository directory {} does not exist on disk (database disk_path is '{}')",
            src_abs.display(),
            repo.disk_path
        ));
    }
    if dest_abs.exists() {
        return Err(format!(
            "destination directory {} already exists on disk",
            dest_abs.display()
        ));
    }

    // ---- move: disk first, then one atomic DB batch; roll the disk
    // ---- back when the database update fails ----
    let dest_parent = dest_abs
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| format!("invalid destination path {}", dest_abs.display()))?;
    let parent_existed = dest_parent.exists();
    fs::create_dir_all(&dest_parent)
        .map_err(|e| format!("create {}: {e}", dest_parent.display()))?;
    if let Err(e) = fs::rename(&src_abs, &dest_abs) {
        if !parent_existed {
            let _ = fs::remove_dir(&dest_parent);
        }
        return Err(format!(
            "rename {} -> {}: {e}",
            src_abs.display(),
            dest_abs.display()
        ));
    }
    let pipelines_moved = match db::move_repository(&conn, repo.id, dest_project.id, &new_disk_rel) {
        Ok(n) => n,
        Err(e) => {
            // Roll the directory back so disk and DB stay consistent.
            match fs::rename(&dest_abs, &src_abs) {
                Ok(()) => {
                    if !parent_existed {
                        let _ = fs::remove_dir(&dest_parent);
                    }
                    return Err(format!(
                        "database update failed ({e}); the repository directory was \
                         moved back to {}, nothing was changed",
                        src_abs.display()
                    ));
                }
                Err(back) => {
                    return Err(format!(
                        "database update failed ({e}) AND rolling the directory back \
                         from {} to {} also failed ({back}); move it back manually \
                         before starting the server",
                        dest_abs.display(),
                        src_abs.display()
                    ));
                }
            }
        }
    };
    // Record the old address so the web UI and git transport can
    // guide callers to the new one. A failure
    // here must not undo the completed move; it only loses the
    // guidance.
    let redirect_note = match db::record_repo_redirect(&conn, src_key, repo_name, dest_key) {
        Ok(()) => format!(
            "okuninushi: the old URL /{src_key}/{repo_name} now guides members of \
             '{dest_key}' to /{dest_key}/{repo_name}"
        ),
        Err(e) => format!(
            "okuninushi: warning: could not record the old-URL redirect ({e}); \
             /{src_key}/{repo_name} will return 404"
        ),
    };
    drop(conn);

    println!(
        "okuninushi: moved repository '{src_key}/{repo_name}' -> '{dest_key}/{repo_name}'"
    );
    println!(
        "okuninushi: disk: {} -> {}",
        src_abs.display(),
        dest_abs.display()
    );
    println!(
        "okuninushi: ci_pipelines re-pointed to project '{dest_key}': {pipelines_moved} row(s)"
    );
    println!(
        "okuninushi: pull requests, issue commit links, branch protection, merge rules \
         and CI repo settings follow automatically (keyed by repository id, which does not change)"
    );
    println!(
        "okuninushi: note: CI variables, webhooks, project plugins and other project-level \
         settings stay with project '{src_key}' and do NOT move"
    );
    println!("{redirect_note}");
    println!(
        "okuninushi: note: members of project '{dest_key}' can now access the repository; \
         members of '{src_key}' who are not members of '{dest_key}' lose access"
    );
    Ok(())
}
