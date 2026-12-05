//! Git repository maintenance: `git commit-graph write`
//! and a light `git gc --auto` for every bare repository, so clone /
//! log / blame stay fast and loose objects do not pile up — the
//! "automatic git housekeeping" pattern larger forges run, sized
//! for a 1 GB-class host.
//!
//! Triggers:
//! - **After a push**, riding on the existing post-push processing
//!   (git_http::process_push), at most once per repository per
//!   interval (`OKUNINUSHI_MAINTENANCE_INTERVAL_HOURS`, default 24).
//!   The work runs on a detached thread; a push never waits for it.
//! - **Manually** from the site-admin page `/admin/maintenance`
//!   (per repository, or all at once).
//!
//! Every run is written to the audit table `maintenance_log` (one
//! row per git command, with its outcome and a trimmed detail), and
//! the admin page shows the recent log. `gc --auto` is git's own
//! "only when worthwhile" mode, so a run on a quiet repository is a
//! cheap no-op; `commit-graph write --reachable` is incremental.

use std::path::PathBuf;
use std::process::Command;

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::db;
use crate::i18n;
use crate::web::{self, esc};
use crate::AppState;

/// Minimum hours between automatic (post-push) runs per repository.
fn interval_hours() -> i64 {
    match std::env::var("OKUNINUSHI_MAINTENANCE_INTERVAL_HOURS") {
        Ok(v) => v.trim().parse::<i64>().ok().filter(|h| *h >= 1).unwrap_or(24),
        Err(_) => 24,
    }
}

/// Run one git command inside a bare repository and return
/// (success, one-line detail). Output is trimmed to its first
/// non-empty line so the audit log stays readable.
fn run_git_step(repo_path: &std::path::Path, args: &[&str]) -> (bool, String) {
    let p = repo_path.to_string_lossy().to_string();
    let mut full: Vec<&str> = vec!["-C", &p];
    full.extend_from_slice(args);
    match Command::new("git").args(&full).output() {
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let detail = stderr
                .lines()
                .chain(stdout.lines())
                .map(|l| l.trim())
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .chars()
                .take(200)
                .collect::<String>();
            (out.status.success(), detail)
        }
        Err(e) => (false, format!("git spawn failed: {e}")),
    }
}

/// Run both maintenance steps for one repository and audit-log
/// them. Returns (all_ok, summary) for the admin page.
pub fn run_for_repo(state: &AppState, repo: &db::Repository, actor_id: i64) -> (bool, String) {
    let path: PathBuf = state.config.repos_dir.join(&repo.disk_path);
    let mut all_ok = true;
    let mut parts: Vec<String> = Vec::new();
    for (kind, args) in [
        ("commit-graph", &["commit-graph", "write", "--reachable"][..]),
        ("gc", &["gc", "--auto", "--quiet"][..]),
    ] {
        let (ok, detail) = if path.is_dir() {
            run_git_step(&path, args)
        } else {
            (false, "repository directory missing".to_string())
        };
        all_ok &= ok;
        parts.push(format!("{kind}: {}", if ok { "ok" } else { "FAILED" }));
        let conn = state.db.lock().unwrap();
        let _ = db::log_maintenance(&conn, repo.id, actor_id, kind, ok, &detail);
    }
    (all_ok, parts.join(", "))
}

/// Post-push ride-along: when the repository's last maintenance is
/// older than the interval, run it on a detached thread. Called
/// from git_http::process_push for both HTTP and SSH pushes.
pub fn maybe_after_push(state: &AppState, repo_id: i64, actor_id: i64) {
    let due = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        match db::last_maintenance_at(&conn, repo_id) {
            Ok(Some(ts)) => db::now_unix() - ts >= interval_hours() * 3600,
            Ok(None) => true,
            Err(_) => false,
        }
    };
    if !due {
        return;
    }
    let state = state.clone();
    std::thread::spawn(move || {
        let repo = {
            let conn = match state.db.lock() {
                Ok(c) => c,
                Err(_) => return,
            };
            db::repo_by_id(&conn, repo_id).ok().flatten()
        };
        if let Some(repo) = repo {
            let _ = run_for_repo(&state, &repo, actor_id);
        }
    });
}

// ---------- site-admin page ----------

fn require_admin(state: &AppState, req: &Request) -> Result<db::User, Response> {
    let user = web::require_user(state, &req.headers)?;
    if !user.is_admin {
        return Err(web::forbidden());
    }
    Ok(user)
}

pub async fn admin_maintenance_page(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &user.locale;
    let (repos, entries) = {
        let conn = state.db.lock().unwrap();
        (
            db::all_repositories(&conn).unwrap_or_default(),
            db::maintenance_recent(&conn, 50).unwrap_or_default(),
        )
    };
    let projects: std::collections::HashMap<i64, db::Project> = {
        let conn = state.db.lock().unwrap();
        repos
            .iter()
            .filter_map(|r| db::project_by_id(&conn, r.project_id).ok().flatten())
            .map(|p| (p.id, p))
            .collect()
    };
    let last_by_repo: std::collections::HashMap<i64, i64> = {
        let conn = state.db.lock().unwrap();
        repos
            .iter()
            .filter_map(|r| {
                db::last_maintenance_at(&conn, r.id)
                    .ok()
                    .flatten()
                    .map(|ts| (r.id, ts))
            })
            .collect()
    };
    let mut rows = String::new();
    for repo in &repos {
        let key = projects
            .get(&repo.project_id)
            .map(|p| p.key.clone())
            .unwrap_or_default();
        let last = last_by_repo
            .get(&repo.id)
            .map(|ts| web::fmt_ts(*ts))
            .unwrap_or_else(|| i18n::t(lang, "admin.maintenance.never"));
        rows.push_str(&format!(
            "<tr><td>{}/{}</td><td>{}</td>\
             <td><form method=\"post\" action=\"/admin/maintenance/run\">{}\
             <input type=\"hidden\" name=\"repo_id\" value=\"{}\">\
             <button type=\"submit\">{}</button></form></td></tr>",
            esc(&key),
            esc(&repo.name),
            esc(&last),
            web::csrf_field(&csrf),
            repo.id,
            i18n::t(lang, "admin.maintenance.run")
        ));
    }
    let mut log_rows = String::new();
    for e in &entries {
        let repo_label = repos
            .iter()
            .find(|r| r.id == e.repo_id)
            .map(|r| {
                let key = projects
                    .get(&r.project_id)
                    .map(|p| p.key.clone())
                    .unwrap_or_default();
                format!("{key}/{}", r.name)
            })
            .unwrap_or_else(|| format!("#{}", e.repo_id));
        let actor = if e.actor_id == 0 {
            i18n::t(lang, "admin.maintenance.actor_auto")
        } else {
            let conn = state.db.lock().unwrap();
            db::user_by_id(&conn, e.actor_id)
                .ok()
                .flatten()
                .map(|u| u.login)
                .unwrap_or_default()
        };
        log_rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            web::fmt_ts(e.created_at),
            esc(&repo_label),
            esc(&e.kind),
            if e.ok {
                i18n::t(lang, "admin.maintenance.ok")
            } else {
                i18n::t(lang, "admin.maintenance.failed")
            },
            esc(&actor),
            esc(&e.detail)
        ));
    }
    let notice = match req.query_get("done") {
        Some(_) => format!(
            "<div class=\"notice\"><p>{}</p></div>",
            i18n::t(lang, "admin.maintenance.done")
        ),
        None => String::new(),
    };
    let crumbs = web::root_crumbs(
        lang,
        vec![(
            i18n::t(lang, "nav.admin_maintenance"),
            "/admin/maintenance".to_string(),
        )],
    );
    let body = format!(
        "{}<h1>{}</h1><p>{}</p>{}\
         <form method=\"post\" action=\"/admin/maintenance/run\">{}\
         <input type=\"hidden\" name=\"repo_id\" value=\"all\">\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>\
         <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th></th></tr>{}</table></div>\
         <h2>{}</h2>\
         <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
        crumbs,
        i18n::t(lang, "admin.maintenance.title"),
        i18n::t(lang, "admin.maintenance.note"),
        notice,
        web::csrf_field(&csrf),
        i18n::t(lang, "admin.maintenance.run_all"),
        i18n::t(lang, "admin.maintenance.col.repo"),
        i18n::t(lang, "admin.maintenance.col.last"),
        rows,
        i18n::t(lang, "admin.maintenance.log"),
        i18n::t(lang, "admin.maintenance.col.when"),
        i18n::t(lang, "admin.maintenance.col.repo"),
        i18n::t(lang, "admin.maintenance.col.kind"),
        i18n::t(lang, "admin.maintenance.col.result"),
        i18n::t(lang, "admin.maintenance.col.actor"),
        i18n::t(lang, "admin.maintenance.col.detail"),
        log_rows
    );
    let title = i18n::t(lang, "admin.maintenance.title");
    web::page(&title, Some(&user), &csrf, &body)
}

pub async fn admin_maintenance_run(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let target = web::field(&form, "repo_id");
    let repos = {
        let conn = state.db.lock().unwrap();
        db::all_repositories(&conn).unwrap_or_default()
    };
    if target == "all" {
        for repo in &repos {
            let _ = run_for_repo(&state, repo, user.id);
        }
    } else if let Ok(id) = target.parse::<i64>() {
        if let Some(repo) = repos.iter().find(|r| r.id == id) {
            let _ = run_for_repo(&state, repo, user.id);
        }
    }
    web::redirect("/admin/maintenance?done=1")
}
