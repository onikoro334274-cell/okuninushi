//! Okuninushi — a self-hosted Git platform with issue tracking,
//! time tracking, a wiki, cross search, and Kanban boards.
//! Pull requests support reviews and merging, with a REST API
//! and branch protection for AI accounts.
//! The Python AI worker lives in `yatagarasu/` and uses only this API.
//! The Gantt chart plots issues by date. AI permission
//! toggles: AI merging and direct AI pushes to the default branch are
//! allowed by default and can be disabled per project (DESIGN.md 5.7).
//! The Redmine-style plugin system runs plugins in separate processes.
//! plugins installed on the server filesystem (`plugins/<id>/plugin.yml`)
//! receive issue/pull/push/time-entry events as JSON, enabled per
//! project (DESIGN.md 5.8, docs/plugins.md).
//!
//! A single-binary, self-hosted Git platform: argon2id auth with session
//! cookies, projects, bare repositories on disk, Git smart-HTTP transport
//! relayed to the git CLI, a server-side rendered code browser, and
//! Redmine-style issues with a status workflow, commit linking
//! (`Refs #n` / `Closes #n`) and a small REST API for future AI workers.
//! Time tracking provides per-issue entries and project reports. The
//! versioned wiki supports attachments, `[[page]]` and `#n` cross
//! references. Cross search covers both issues and wiki pages.
//! The web stack is the in-house `kunitokotachi` framework (no axum/hyper).
//!
//! Configuration (environment):
//!   OKUNINUSHI_BIND              listen address (default 127.0.0.1:3000)
//!   OKUNINUSHI_DATA_DIR          data directory (default ./data)
//!   OKUNINUSHI_ALLOW_REGISTRATION  "0" to disable the registration page
//!   OKUNINUSHI_LOCALES_DIR       directory with locale files (ja.yml,
//!                            en.yml, ...); defaults to `locales/` next
//!                            to the executable or in the working dir
//!   OKUNINUSHI_PLUGINS_DIR       directory with installed plugins
//!                            (`<id>/plugin.yml`); defaults to `plugins/`
//!                            next to the executable or in the working
//!                            dir, then `<data dir>/plugins`
//!   OKUNINUSHI_THEMES_DIR        directory with installed themes
//!                            (`<id>/theme.css`); defaults to `themes/`
//!                            next to the executable or in the working
//!                            dir, then `<data dir>/themes`. The site
//!                            admin selects a theme on /admin/theme
//!   OKUNINUSHI_ADMIN_USER / OKUNINUSHI_ADMIN_PASSWORD
//!                            create this site admin on first boot (only
//!                            while the users table is empty)
//!   OKUNINUSHI_TRUSTED_PROXIES   comma-separated IPs of reverse proxies
//!                            whose X-Forwarded-For / -Proto headers
//!                            may be trusted (e.g. "127.0.0.1" for a
//!                            same-host ukihashi). Unset = forwarding
//!                            headers are ignored (docs/security.md R-1)
//!   OKUNINUSHI_TIMEZONE          site-wide default display time zone:
//!                            a zone name such as
//!                            "Asia/Tokyo" or a fixed offset such as
//!                            "+09:00". Fixed offsets only (no DST).
//!                            Unset = UTC. Users can override it on
//!                            their settings screen.
//!   OKUNINUSHI_SSH_PORT          port of the SSH service used in the
//!                            SSH clone URL shown on repository pages
//!                            (default 22)
//!
//! Subcommands:
//!   okuninushi serve             run the server (default)
//!   okuninushi create-admin <login> <password> [display name]
//!   okuninushi create-runner <name> [--description <text>]
//!                            [--project <key>]...
//!                            register a CI runner and print a fresh
//!                            runner token, once; each --project
//!                            restricts the runner to that project
//!                            (without any --project the runner
//!                            may claim jobs from all projects)
//!   okuninushi create-ai-user <login> [display name] [--project <key>]
//!                            create an AI account (users.is_ai) and
//!                            print a fresh API token for it, once;
//!                            --project also adds it as a developer
//!                            member of that project
//!   okuninushi add-project-member <login> <project key> [role]
//!                            add an existing user to a project
//!                            (role: admin | developer | viewer,
//!                            default developer)
//!   okuninushi fill-standard-transitions
//!                            add the standard status transitions
//!                            any tracker is missing (the same
//!                            operation as the workflow page's fill
//!                            button).
//!                            Only missing pairs are added —
//!                            customised workflows are never
//!                            rewritten — and the command is
//!                            idempotent
//!   okuninushi ssh-authorized-keys
//!                            print authorized_keys lines for sshd's
//!                            AuthorizedKeysCommand (Git over SSH;
//!                            transport delegated to OpenSSH, see
//!                            ssh.rs and README.md)
//!   okuninushi ssh-shell <login> the forced command sshd runs for an
//!                            authenticated key; serves one
//!                            git-upload-pack / git-receive-pack
//!   okuninushi backup ...        create / list / verify / restore a
//!                            whole-site backup archive (backup.rs;
//!                            see README.md, "Backup / restore")
//!   okuninushi rescan-refs <key>/<repo> [--apply-effects]
//!                            re-scan a repository's whole history
//!                            and link its commits to issues; links
//!                            only unless --apply-effects also
//!                            applies Closes transitions and @time
//!                            entries (server must be stopped)
//!   okuninushi repo-move <source-key>/<repo-name> <dest-key>
//!                            move a repository to another project
//!                            (server must be stopped; CI variables
//!                            and webhooks stay with the source
//!                            project)
//!   okuninushi export <project key> --out <dir>
//!                            write a project in the migration
//!                            intermediate format that
//!                            mikazuchi-import reads (see
//!                            docs/migration.md)

mod api;
mod assets;
mod futsunushi;
mod automation;
mod automation_web;
mod ukemochi;
mod hayatama;
mod hayatama_api;
mod hayatama_config;
mod hayatama_web;
mod db;
mod gantt_web;
mod milestones_web;
mod git_http;
mod lfs;
mod git_ops;
mod highlight;
mod holidays;
mod i18n;
mod issues_web;
mod kanban_web;
mod sukunabikona_web;
mod maintenance;
mod markdown;
mod kotoshironushi_web;
mod kotoshironushi;
mod sarutahiko;
mod pulls_web;
mod releases_web;
mod replies_web;
mod site_admin;
mod users_admin;
mod ssh;
mod templates_web;
mod themes;
mod tz;
mod futsunushi_totp;
mod web;
mod kotoshironushi_hooks;
mod kotoshironushi_hooks_web;
mod wiki_web;
mod workflow_def;
mod workflow_web;
mod access_log;
mod ci_cron;
mod export;
mod repo_move;
mod rescan;

use kunitokotachi::router::RouteOpts;
use kunitokotachi::{Handler, Request, Response, Router};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub struct Config {
    pub bind: String,
    pub data_dir: PathBuf,
    pub repos_dir: PathBuf,
    pub db_path: PathBuf,
    /// Wiki attachment files: <attachments_dir>/<page_id>/<stored name>.
    pub attachments_dir: PathBuf,
    pub allow_registration: bool,
    /// Direct peers whose X-Forwarded-* headers are trusted
    /// (OKUNINUSHI_TRUSTED_PROXIES). Empty = never trust them.
    pub trusted_proxies: Vec<std::net::IpAddr>,
    /// Site-wide default display time zone (OKUNINUSHI_TIMEZONE).
    /// UTC when unset or invalid.
    pub site_timezone: tz::Tz,
    /// Port of the SSH service used in the SSH clone URL shown on
    /// repository pages (OKUNINUSHI_SSH_PORT). 22 when unset or
    /// invalid.
    pub ssh_port: u16,
    /// Git LFS object store root: <lfs_dir>/<repo id>/objects/...
    /// (OKUNINUSHI_LFS_DIR; default <data_dir>/lfs). docs/lfs-design.md.
    pub lfs_dir: PathBuf,
    /// Largest single LFS object in bytes
    /// (OKUNINUSHI_LFS_MAX_OBJECT_BYTES; default 256 MiB, which stays
    /// under ukihashi's --max-body-mb default of 512).
    pub lfs_max_object: u64,
    /// Total LFS bytes one repository may hold
    /// (OKUNINUSHI_LFS_MAX_REPO_BYTES; default 4 GiB; 0 = unlimited).
    pub lfs_max_repo: u64,
}

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<db::Db>,
    pub config: Config,
    /// Web login failures, keyed by client IP (10 per 15 min).
    pub limiter: Arc<futsunushi::LoginLimiter>,
    /// Git/API Basic-auth failures, keyed by `client-ip|login`
    /// (20 per 15 min). docs/security.md R-2.
    pub auth_limiter: Arc<futsunushi::LoginLimiter>,
}

impl AppState {
    fn new(config: Config) -> Result<AppState, String> {
        // The site default display zone is process-wide so that
        // rendering outside a request (background jobs) uses it
        // too; per-request overrides are resolved by tz_layer.
        tz::set_site_default(config.site_timezone.clone());
        i18n::init();
        let conn = db::open_db(&config.db_path).map_err(|e| e.to_string())?;
        Ok(AppState {
            db: Arc::new(db::Db::new(conn)),
            config,
            limiter: Arc::new(futsunushi::LoginLimiter::default()),
            auth_limiter: Arc::new(futsunushi::LoginLimiter::with_limit(20)),
        })
    }
}

fn load_config() -> Config {
    let data_dir = std::env::var("OKUNINUSHI_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data"));
    let trusted_proxies = std::env::var("OKUNINUSHI_TRUSTED_PROXIES")
        .map(|v| {
            v.split(',')
                .filter_map(|part| {
                    let part = part.trim();
                    match part.parse::<std::net::IpAddr>() {
                        Ok(ip) => Some(ip),
                        Err(_) => {
                            if !part.is_empty() {
                                eprintln!(
                                    "okuninushi: ignoring invalid OKUNINUSHI_TRUSTED_PROXIES entry '{part}'"
                                );
                            }
                            None
                        }
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let site_timezone = match std::env::var("OKUNINUSHI_TIMEZONE") {
        Ok(v) if !v.trim().is_empty() => match tz::parse(&v) {
            Some(parsed) => parsed,
            None => {
                eprintln!(
                    "okuninushi: ignoring invalid OKUNINUSHI_TIMEZONE '{v}' \
                     (want a zone name such as Asia/Tokyo or an offset such as +09:00); \
                     falling back to UTC"
                );
                tz::Tz::utc()
            }
        },
        _ => tz::Tz::utc(),
    };
    let ssh_port = match std::env::var("OKUNINUSHI_SSH_PORT") {
        Ok(v) if !v.trim().is_empty() => match v.trim().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                eprintln!(
                    "okuninushi: ignoring invalid OKUNINUSHI_SSH_PORT '{v}' \
                     (want a port number such as 22 or 2222); \
                     falling back to 22"
                );
                22
            }
        },
        _ => 22,
    };
    let env_bytes = |name: &str, default: u64| -> u64 {
        match std::env::var(name) {
            Ok(v) if !v.trim().is_empty() => match v.trim().parse::<u64>() {
                Ok(n) => n,
                Err(_) => {
                    eprintln!(
                        "okuninushi: ignoring invalid {name} '{v}' (want a number of bytes); \
                         using {default}"
                    );
                    default
                }
            },
            _ => default,
        }
    };
    let lfs_dir = match std::env::var("OKUNINUSHI_LFS_DIR") {
        Ok(v) if !v.trim().is_empty() => PathBuf::from(v.trim()),
        _ => data_dir.join("lfs"),
    };
    let lfs_max_object = env_bytes("OKUNINUSHI_LFS_MAX_OBJECT_BYTES", 256 * 1024 * 1024);
    let lfs_max_repo = env_bytes("OKUNINUSHI_LFS_MAX_REPO_BYTES", 4 * 1024 * 1024 * 1024);
    Config {
        lfs_dir,
        lfs_max_object,
        lfs_max_repo,
        bind: std::env::var("OKUNINUSHI_BIND").unwrap_or_else(|_| "127.0.0.1:3000".to_string()),
        repos_dir: data_dir.join("repos"),
        db_path: data_dir.join("okuninushi.db"),
        attachments_dir: data_dir.join("wiki_files"),
        data_dir,
        allow_registration: std::env::var("OKUNINUSHI_ALLOW_REGISTRATION")
            .map(|v| v != "0")
            .unwrap_or(true),
        trusted_proxies,
        site_timezone,
        ssh_port,
    }
}

/// Adapt an `async fn(AppState, Request) -> Response` into a route handler
/// closure for kunitokotachi's Router.
fn h<F, Fut>(
    state: &AppState,
    f: F,
) -> impl Fn(Request) -> kunitokotachi::router::BoxFuture<Response> + Send + Sync + 'static
where
    F: Fn(AppState, Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    let state = state.clone();
    let f = Arc::new(f);
    move |req: Request| -> kunitokotachi::router::BoxFuture<Response> {
        let state = state.clone();
        let f = f.clone();
        Box::pin(async move { f(state, req).await })
    }
}

/// Ensure a CSRF cookie exists so forms can use the double-submit pattern
/// (see futsunushi::csrf_valid). Security headers themselves come from the
/// framework's built-in middleware.
///
/// When the request carries no CSRF cookie, the freshly issued token
/// is also injected into the request's Cookie header before the
/// handler runs. Without that, a first-visit form would be rendered
/// with an *empty* csrf_token field (handlers read the token from the
/// request cookie) while the browser stores the new cookie from this
/// very response — so the first submit of any form (login included)
/// always failed the double-submit check with a 403. Injecting the
/// token makes the rendered form and the Set-Cookie agree from the
/// very first page load.
fn csrf_cookie_layer(mut req: Request, next: Handler) -> kunitokotachi::router::BoxFuture<Response> {
    Box::pin(async move {
        let issued = if req.cookie(futsunushi::CSRF_COOKIE).is_none() {
            let token = futsunushi::random_token();
            match req.headers.get("cookie") {
                Some(existing) => {
                    let merged = format!("{existing}; {}={token}", futsunushi::CSRF_COOKIE);
                    req.headers.set("cookie", &merged);
                }
                None => {
                    req.headers
                        .set("cookie", &format!("{}={token}", futsunushi::CSRF_COOKIE));
                }
            }
            Some(token)
        } else {
            None
        };
        let mut resp = next(req).await;
        if let Some(token) = issued {
            resp.headers
                .append("set-cookie", &futsunushi::csrf_cookie_header(&token));
        }
        resp
    })
}

/// Resolve the display time zone for one request: the
/// session user's own setting when they have one, else the
/// effective site default (the site setting `timezone` from the
/// admin screen, then the `OKUNINUSHI_TIMEZONE` environment
/// value). Resolution reads the
/// session cookie directly (not `current_user`) so it also works
/// for handlers that resolve the user themselves; an absent or
/// stale session simply falls back to the site default.
fn resolve_request_tz(state: &AppState, headers: &kunitokotachi::Headers) -> tz::Tz {
    // One DB lock covers both reads: the session user's own
    // setting and the site setting behind the site default.
    let (user_spec, site_default) = {
        let conn = match state.db.lock() {
            Ok(conn) => conn,
            Err(_) => return state.config.site_timezone.clone(),
        };
        let site_default =
            tz::effective_site_default(&conn, &state.config.site_timezone);
        let user_spec = (|| {
            let raw = futsunushi::cookie_value(headers, futsunushi::SESSION_COOKIE)?;
            let uid = db::session_user_id(&conn, &futsunushi::sha256_hex(&raw))
                .ok()??;
            db::user_timezone(&conn, uid).ok()?
        })();
        (user_spec, site_default)
    };
    match user_spec {
        Some(spec) => tz::parse(&spec).unwrap_or_else(|| site_default.clone()),
        None => site_default,
    }
}

/// Middleware: run the rest of the chain inside the request's
/// display-zone scope, so `web::fmt_ts` and the "today" helpers
/// render in that zone without every handler threading a zone
/// argument through (see tz.rs).
fn tz_layer(
    state: AppState,
) -> impl Fn(Request, Handler) -> kunitokotachi::router::BoxFuture<Response> + Send + Sync {
    move |req: Request, next: Handler| -> kunitokotachi::router::BoxFuture<Response> {
        let tz = resolve_request_tz(&state, &req.headers);
        Box::pin(async move { tz::with_tz(tz, next(req)).await })
    }
}

/// Forced-password-change gate: a web session whose
/// account is flagged in
/// `user_password_flags` is redirected to the change form before
/// any other web page is served. The gate deliberately applies
/// ONLY to the browser surface:
///   * `/api/...` (API tokens and Basic auth), the git transport
///     (paths containing `.git/`) and SSH are never gated, so a
///     migrated service / AI account keeps working with its
///     initial password until a human signs in on the web;
///   * the login / registration / TOTP pages, static assets,
///     logout and the change form itself stay reachable, so the
///     flagged user can always complete (or abandon) the change.
fn password_change_gate_layer(
    state: AppState,
) -> impl Fn(Request, Handler) -> kunitokotachi::router::BoxFuture<Response> + Send + Sync {
    move |req: Request, next: Handler| -> kunitokotachi::router::BoxFuture<Response> {
        let state = state.clone();
        Box::pin(async move {
            let path = req.path.clone();
            let exempt = path.starts_with("/api/")
                || path.starts_with("/assets/")
                || path.contains(".git/")
                || matches!(
                    path.as_str(),
                    "/login"
                        | "/login/totp"
                        | "/register"
                        | "/logout"
                        | "/settings/password-required"
                );
            if !exempt {
                if let Some(user) = futsunushi::current_user(&state, &req.headers) {
                    let required = {
                        let conn = state.db.lock().unwrap();
                        db::password_change_required(&conn, user.id).unwrap_or(false)
                    };
                    if required {
                        return Response::redirect("/settings/password-required");
                    }
                }
            }
            next(req).await
        })
    }
}

fn build_router(state: AppState) -> Router {
    const GIT_LIMIT: u64 = 512 * 1024 * 1024;
    let git_opts = RouteOpts {
        body_limit: GIT_LIMIT,
        streaming_body: true,
    };

    Router::new()
        .middleware(kunitokotachi::middleware::access_log())
        .middleware(kunitokotachi::middleware::security_headers())
        .middleware(csrf_cookie_layer)
        .middleware(tz_layer(state.clone()))
        .middleware(password_change_gate_layer(state.clone()))
        // Git transport (Basic auth only, streamed bodies).
        .route("GET", "/:project/:repo/info/refs", git_opts, {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { git_http::info_refs(s, req).await }
            }
        })
        .route("POST", "/:project/:repo/:service", git_opts, {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { git_http::service_rpc(s, req).await }
            }
        })
        // Git LFS (Batch API + basic transfer; Basic auth like git).
        .route("POST", "/:project/:repo/info/lfs/objects/batch", RouteOpts {
            body_limit: lfs::BATCH_BODY_LIMIT,
            streaming_body: false,
        }, {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { lfs::batch(s, req).await }
            }
        })
        .route("PUT", "/:project/:repo/info/lfs/objects/:oid", RouteOpts {
            body_limit: state.config.lfs_max_object,
            streaming_body: true,
        }, {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { lfs::upload(s, req).await }
            }
        })
        .route("GET", "/:project/:repo/info/lfs/objects/:oid", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { lfs::download(s, req).await }
            }
        })
        .route("POST", "/:project/:repo/info/lfs/verify", RouteOpts {
            body_limit: lfs::VERIFY_BODY_LIMIT,
            streaming_body: false,
        }, {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { lfs::verify(s, req).await }
            }
        })
        // REST API (token/Basic auth only; see api.rs).
        .route("GET", "/api/v1/projects/:key/issues", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::list_issues(s, req).await }
            }
        })
        .route("POST", "/api/v1/projects/:key/issues", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::create_issue(s, req).await }
            }
        })
        // Fetch the same issue by its per-project number
        // (the number the web UI shows), plus the global status /
        // tracker master lists.
        .route("GET", "/api/v1/projects/:key/issues/:number", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::get_issue_by_number(s, req).await }
            }
        })
        .route("GET", "/api/v1/statuses", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::list_statuses(s, req).await }
            }
        })
        .route("GET", "/api/v1/trackers", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::list_trackers(s, req).await }
            }
        })
        .route("GET", "/api/v1/issues/:id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::get_issue(s, req).await }
            }
        })
        .route("PATCH", "/api/v1/issues/:id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::patch_issue(s, req).await }
            }
        })
        .route("GET", "/api/v1/issues/:id/transitions", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::issue_transitions(s, req).await }
            }
        })
        .route("GET", "/api/v1/issues/:id/time_entries", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::list_time_entries(s, req).await }
            }
        })
        .route("POST", "/api/v1/issues/:id/time_entries", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::create_time_entry(s, req).await }
            }
        })
        .route("DELETE", "/api/v1/time_entries/:id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::delete_time_entry(s, req).await }
            }
        })
        .route("PATCH", "/api/v1/time_entries/:id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::patch_time_entry(s, req).await }
            }
        })
        // Issue comments, project repositories, pull requests
        // (the surface the Python AI worker uses).
        .route("POST", "/api/v1/issues/:id/comments", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::create_issue_comment(s, req).await }
            }
        })
        .route("DELETE", "/api/v1/issues/:id/comments/:comment_id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::delete_issue_comment(s, req).await }
            }
        })
        .route("PATCH", "/api/v1/issues/:id/comments/:comment_id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::update_issue_comment(s, req).await }
            }
        })
        .route("GET", "/api/v1/projects/:key/repos", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::list_project_repos(s, req).await }
            }
        })
        .route("GET", "/api/v1/repos/:id/pulls", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::list_pulls(s, req).await }
            }
        })
        .route("POST", "/api/v1/repos/:id/pulls", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::create_pull(s, req).await }
            }
        })
        .route("GET", "/api/v1/pulls/:id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::get_pull(s, req).await }
            }
        })
        .route("POST", "/api/v1/pulls/:id/comments", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::create_pull_comment(s, req).await }
            }
        })
        .route("POST", "/api/v1/pulls/:id/merge", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::merge_pull(s, req).await }
            }
        })
        // Releases (5.43): list / create / get / update / delete,
        // asset upload + download, and streamed source archives.
        // The asset upload takes the raw bytes as the body, so its
        // route raises the body limit like the wiki attachment
        // route does.
        .route("GET", "/api/v1/repos/:id/releases", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::list_releases(s, req).await }
            }
        })
        .route("POST", "/api/v1/repos/:id/releases", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::create_release(s, req).await }
            }
        })
        .route("GET", "/api/v1/repos/:id/releases/:release_id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::get_release(s, req).await }
            }
        })
        .route("PATCH", "/api/v1/repos/:id/releases/:release_id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::update_release(s, req).await }
            }
        })
        .route("DELETE", "/api/v1/repos/:id/releases/:release_id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::delete_release(s, req).await }
            }
        })
        .route("GET", "/api/v1/repos/:id/releases/tags/:tag", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::get_release_by_tag(s, req).await }
            }
        })
        .route("GET", "/api/v1/repos/:id/releases/:release_id/assets", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::list_release_assets(s, req).await }
            }
        })
        .route(
            "POST",
            "/api/v1/repos/:id/releases/:release_id/assets",
            RouteOpts { body_limit: 128 * 1024 * 1024, streaming_body: false },
            {
                let s = state.clone();
                move |req: Request| {
                    let s = s.clone();
                    async move { api::upload_release_asset(s, req).await }
                }
            },
        )
        .route("GET", "/api/v1/repos/:id/releases/:release_id/assets/:asset_id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::download_release_asset(s, req).await }
            }
        })
        .route("DELETE", "/api/v1/repos/:id/releases/:release_id/assets/:asset_id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::delete_release_asset(s, req).await }
            }
        })
        .route("GET", "/api/v1/repos/:id/archive", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { api::download_archive(s, req).await }
            }
        })
        // CI/CD: the runner API accepts runner tokens
        // only; the pipeline REST endpoints use normal API auth.
        .route("POST", "/api/v1/ci/runners/heartbeat", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::runner_heartbeat(s, req).await }
            }
        })
        .route("GET", "/api/v1/ci/jobs/next", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::runner_next_job(s, req).await }
            }
        })
        .route("POST", "/api/v1/ci/jobs/:id/log", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::runner_job_log(s, req).await }
            }
        })
        .route("POST", "/api/v1/ci/jobs/:id/finish", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::runner_job_finish(s, req).await }
            }
        })
        .route("POST", "/api/v1/ci/jobs/:id/artifacts", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::runner_job_artifact(s, req).await }
            }
        })
        .route("GET", "/api/v1/ci/jobs/:id/artifacts", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::runner_job_download_list(s, req).await }
            }
        })
        .route("GET", "/api/v1/ci/jobs/:id/artifacts/:artifact_id", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::runner_job_download_file(s, req).await }
            }
        })
        .route("GET", "/api/v1/ci/pending", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::ci_pending(s, req).await }
            }
        })
        .route("GET", "/api/v1/repos/:id/pipelines", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::list_pipelines(s, req).await }
            }
        })
        .route("POST", "/api/v1/repos/:id/pipelines", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::create_pipeline(s, req).await }
            }
        })
        .route("POST", "/api/v1/pipelines/:id/rerun", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::rerun_pipeline(s, req).await }
            }
        })
        .route("POST", "/api/v1/pipelines/:id/cancel", RouteOpts::default(), {
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { hayatama_api::cancel_pipeline(s, req).await }
            }
        })
        // Static assets. The kanban drag-and-drop script and the
        // application stylesheet are served as external files so the
        // CSP can stay at `default-src 'self'` with no inline-script
        // allowance and no design CSS in <style> blocks
        // (docs/security.md, kanban CSP fix). "assets" is a reserved
        // key, so this can never collide with a project.
        .get("/assets/kanban.js", h(&state, kanban_web::kanban_js_asset))
        .get("/assets/app.css", h(&state, assets::app_css_asset))
        .get("/assets/icon-256.png", h(&state, assets::icon_asset))
        .get("/favicon.ico", h(&state, assets::favicon_asset))
        .get("/assets/nav.js", h(&state, assets::nav_js_asset))
        .get("/assets/keys.js", h(&state, assets::keys_js_asset))
        .get("/assets/scope.js", h(&state, assets::scope_js_asset))
        // Theme stylesheet (Redmine-style CSS customization). The
        // file lives on the server filesystem under the themes dir;
        // only the *selection* is made in the web UI (themes.rs).
        .get("/assets/themes/:file", h(&state, themes::theme_css_asset))
        // Web UI.
        .get("/", h(&state, web::dashboard))
        .get("/login", h(&state, web::login_page))
        .post("/login", h(&state, web::login_submit))
        // TOTP second step of web login: the challenge
        // cookie issued by the password step is traded for a
        // session here.
        .get("/login/totp", h(&state, futsunushi_totp::challenge_page))
        .post("/login/totp", h(&state, futsunushi_totp::challenge_submit))
        .get("/register", h(&state, web::register_page))
        .post("/register", h(&state, web::register_submit))
        .post("/logout", h(&state, web::logout_submit))
        .get("/projects/new", h(&state, web::new_project_page))
        .post("/projects", h(&state, web::create_project))
        .get("/settings", h(&state, web::settings_page))
        .post("/settings/language", h(&state, web::set_language_submit))
        .post("/settings/timezone", h(&state, web::set_timezone_submit))
        .post("/settings/password", h(&state, web::change_password))
        // Forced password change: the only web page a flagged
        // account can use besides logout.
        .get("/settings/password-required", h(&state, web::password_required_page))
        .post("/settings/password-required", h(&state, web::password_required_submit))
        // Two-factor authentication: enrollment,
        // confirmation (issues the one-time recovery codes) and
        // disable, all owner-only.
        .get("/settings/totp", h(&state, futsunushi_totp::settings_page))
        .post("/settings/totp/begin", h(&state, futsunushi_totp::begin_submit))
        .post("/settings/totp/confirm", h(&state, futsunushi_totp::confirm_submit))
        .post("/settings/totp/disable", h(&state, futsunushi_totp::disable_submit))
        .get("/settings/keys", h(&state, web::keys_page))
        .post("/settings/keys", h(&state, web::create_key))
        .post("/settings/keys/delete", h(&state, web::delete_key))
        .get("/settings/tokens", h(&state, web::tokens_page))
        .post("/settings/tokens", h(&state, web::create_token))
        .post("/settings/tokens/delete", h(&state, web::delete_token))
        // Saved replies: personal canned comment texts.
        .get("/settings/replies", h(&state, replies_web::replies_page))
        .post("/settings/replies", h(&state, replies_web::reply_create))
        .post("/settings/replies/:id", h(&state, replies_web::reply_update))
        .post("/settings/replies/:id/delete", h(&state, replies_web::reply_delete))
        // Dashboard to-do dismissal.
        .post("/todos/dismiss", h(&state, web::todo_dismiss_submit))
        // Notification center: list, open (marks read),
        // bulk mark-read, and the personal mail preferences submit.
        .get("/notifications", h(&state, kotoshironushi_web::notifications_page))
        .post("/notifications/:id/open", h(&state, kotoshironushi_web::notification_open_submit))
        .post("/notifications/read_all", h(&state, kotoshironushi_web::notifications_read_all_submit))
        .post("/settings/notifications", h(&state, kotoshironushi_web::settings_notifications_submit))
        // Site administration: theme selection (site admins only;
        // "admin" is a reserved key so this cannot collide with a
        // project page).
        .get("/admin/theme", h(&state, themes::admin_theme_page))
        .post("/admin/theme", h(&state, themes::admin_theme_submit))
        // Site administration: holiday calendar (site admins only).
        // Uses the same reserved "admin" prefix as the theme page.
        .get("/admin/holidays", h(&state, holidays::admin_holidays_page))
        .post("/admin/holidays", h(&state, holidays::admin_holidays_add))
        .post("/admin/holidays/fetch", h(&state, holidays::admin_holidays_fetch))
        .post("/admin/holidays/delete", h(&state, holidays::admin_holidays_delete))
        // Site administration: CI runners (site admins only).
        // Registration shows the token exactly once.
        .get("/admin/runners", h(&state, hayatama_web::admin_runners_page))
        .post("/admin/runners", h(&state, hayatama_web::admin_runner_create))
        .post("/admin/runners/:id/delete", h(&state, hayatama_web::admin_runner_delete))
        .post("/admin/runners/:id/projects", h(&state, hayatama_web::admin_runner_projects))
        // Site administration: site settings — the
        // registration open/closed switch.
        .get("/admin/site", h(&state, site_admin::admin_site_page))
        .post("/admin/site", h(&state, site_admin::admin_site_submit))
        // Site administration: SMTP settings for the optional mail
        // notifications.
        .post("/admin/site/smtp", h(&state, site_admin::admin_smtp_submit))
        // Site administration: forced password change switch.
        .post("/admin/site/password-change", h(&state, site_admin::admin_password_change_submit))
        // Site administration: site default time zone.
        .post("/admin/site/timezone", h(&state, site_admin::site_timezone_submit))
        // Site administration: default webhooks, copied
        // into every new project.
        .get("/admin/webhooks", h(&state, kotoshironushi_hooks_web::admin_webhooks_page))
        .post("/admin/webhooks", h(&state, kotoshironushi_hooks_web::webhook_create))
        .post("/admin/webhooks/:id", h(&state, kotoshironushi_hooks_web::webhook_update))
        .post("/admin/webhooks/:id/delete", h(&state, kotoshironushi_hooks_web::webhook_delete))
        .post("/admin/webhooks/:id/test", h(&state, kotoshironushi_hooks_web::webhook_test))
        .get("/admin/webhooks/:id/deliveries", h(&state, kotoshironushi_hooks_web::deliveries_page))
        .post("/admin/webhooks/:id/deliveries/:did/redeliver", h(&state, kotoshironushi_hooks_web::delivery_redeliver))
        // Site administration: git maintenance — run
        // commit-graph / gc per repository or all, with the audit
        // log of past runs.
        .get("/admin/maintenance", h(&state, maintenance::admin_maintenance_page))
        .post("/admin/maintenance/run", h(&state, maintenance::admin_maintenance_run))
        // Site administration: plugin provider approval
        // — the first stage of the two-stage provider
        // enablement; project-level enabling stays on the project
        // settings page.
        .get("/admin/plugins", h(&state, sarutahiko::admin_plugins_page))
        .post("/admin/plugins", h(&state, sarutahiko::admin_plugins_submit))
        // Site administration: user management — list,
        // create, edit, activate/deactivate, admin grant/revoke
        // and password reset, with self / last-admin guards.
        .get("/admin/users", h(&state, users_admin::admin_users_page))
        .post("/admin/users", h(&state, users_admin::admin_users_create))
        .get("/admin/users/:id/edit", h(&state, users_admin::admin_user_edit_page))
        .post("/admin/users/:id", h(&state, users_admin::admin_user_update))
        .post("/admin/users/:id/password", h(&state, users_admin::admin_user_password))
        .post("/admin/users/:id/active", h(&state, users_admin::admin_user_active))
        .post("/admin/users/:id/admin", h(&state, users_admin::admin_user_admin))
        // Project CI settings: variables and the
        // per-repository CI-required flag, on the settings page.
        .post("/:key/settings/ci_variables", h(&state, hayatama_web::ci_variable_upsert))
        .post("/:key/settings/ci_variables/delete", h(&state, hayatama_web::ci_variable_delete))
        .post("/:key/settings/ci_required", h(&state, hayatama_web::ci_required_update))
        // CI schedules (cron triggers), on the settings page.
        .post("/:key/settings/ci_schedules", h(&state, hayatama_web::ci_schedule_create))
        .post("/:key/settings/ci_schedules/toggle", h(&state, hayatama_web::ci_schedule_toggle))
        .post("/:key/settings/ci_schedules/delete", h(&state, hayatama_web::ci_schedule_delete))
        // Human branch protection, on the settings page.
        .post("/:key/settings/branch_protection", h(&state, hayatama_web::branch_protection_update))
        // Automation + webhooks, on the settings page.
        .post("/:key/settings/rules", h(&state, automation_web::rule_create))
        .post("/:key/settings/rules/:id/delete", h(&state, automation_web::rule_delete))
        .post("/:key/settings/automation", h(&state, automation_web::automation_update))
        .post("/:key/settings/webhooks", h(&state, kotoshironushi_hooks_web::webhook_create))
        .post("/:key/settings/webhooks/:id", h(&state, kotoshironushi_hooks_web::webhook_update))
        .post("/:key/settings/webhooks/:id/delete", h(&state, kotoshironushi_hooks_web::webhook_delete))
        .post("/:key/settings/webhooks/:id/test", h(&state, kotoshironushi_hooks_web::webhook_test))
        .get("/:key/settings/webhooks/:id/deliveries", h(&state, kotoshironushi_hooks_web::deliveries_page))
        .post("/:key/settings/webhooks/:id/deliveries/:did/redeliver", h(&state, kotoshironushi_hooks_web::delivery_redeliver))
        .get("/:key", h(&state, web::project_page))
        .get("/:key/settings", h(&state, web::project_settings_page))
        .post("/:key/members", h(&state, web::add_member))
        .post("/:key/members/delete", h(&state, web::remove_member))
        .post("/:key/ai_settings", h(&state, web::update_ai_settings))
        .post("/:key/settings/pr_template", h(&state, web::update_pr_template))
        .post("/:key/settings/merge_rules", h(&state, web::update_merge_rule))
        .post("/:key/settings/default_branch", h(&state, web::update_default_branch))
        .post("/:key/plugins", h(&state, web::update_plugin_settings))
        .post("/:key/repos", h(&state, web::create_repo))
        .get("/:key/issues", h(&state, issues_web::list_issues_page))
        .get("/:key/issues/triage", h(&state, issues_web::triage_issues_page))
        .get("/:key/issues.csv", h(&state, issues_web::issues_csv))
        .get("/:key/issues/new", h(&state, issues_web::new_issue_page))
        .post("/:key/issues", h(&state, issues_web::create_issue_submit))
        .post("/:key/issues/filters", h(&state, issues_web::save_issue_filter_submit))
        .post("/:key/issues/filters/:fid/delete", h(&state, issues_web::delete_issue_filter_submit))
        .get("/:key/issues/:number", h(&state, issues_web::issue_detail_page))
        .post("/:key/issues/:number/update", h(&state, issues_web::update_issue_submit))
        .post("/:key/issues/:number/comments", h(&state, issues_web::add_comment_submit))
        .post("/:key/issues/:number/relations", h(&state, issues_web::add_relation_submit))
        .post("/:key/issues/:number/milestone", h(&state, issues_web::milestone_assign_submit))
        // Milestones.
        .get("/:key/milestones", h(&state, milestones_web::milestones_page))
        .post("/:key/milestones", h(&state, milestones_web::milestone_create))
        .post("/:key/milestones/:id", h(&state, milestones_web::milestone_update))
        .post("/:key/milestones/:id/closed", h(&state, milestones_web::milestone_closed))
        .post("/:key/issues/:number/relations/:rid/delete", h(&state, issues_web::delete_relation_submit))
        // Kanban boards. `/my/board` and `/:key/board` win
        // over `/:key/:repo` by literal-segment count.
        .get("/my/board", h(&state, kanban_web::my_board_page))
        .get("/:key/board", h(&state, kanban_web::board_page))
        // Gantt chart. `/:key/gantt` beats
        // `/:key/:repo` by literal-segment count, like the board.
        .get("/:key/gantt", h(&state, gantt_web::gantt_page))
        .post("/:key/board/wip", h(&state, kanban_web::set_wip_submit))
        .post("/:key/issues/:number/move", h(&state, kanban_web::move_issue_submit))
        // Tracker / status administration.
        // Definitions are site-global; the page requires the
        // project's admin role. `/:key/workflow` beats `/:key/:repo`
        // by literal-segment count, like the board.
        .get("/:key/workflow", h(&state, workflow_web::workflow_page))
        .post("/:key/workflow/trackers", h(&state, workflow_web::tracker_create))
        .post("/:key/workflow/trackers/:id", h(&state, workflow_web::tracker_update))
        .post("/:key/workflow/trackers/:id/delete", h(&state, workflow_web::tracker_delete))
        .post("/:key/workflow/trackers/:id/transitions", h(&state, workflow_web::transitions_update))
        .post("/:key/workflow/fill-transitions", h(&state, workflow_web::transitions_fill))
        .post("/:key/workflow/statuses", h(&state, workflow_web::status_create))
        .post("/:key/workflow/statuses/:id", h(&state, workflow_web::status_update))
        .post("/:key/workflow/statuses/:id/delete", h(&state, workflow_web::status_delete))
        // Global issue templates: site-global like the
        // trackers/statuses above, managed on the workflow page.
        .post("/:key/workflow/templates", h(&state, templates_web::workflow_template_create))
        .post("/:key/workflow/templates/:id", h(&state, templates_web::workflow_template_update))
        .post("/:key/workflow/templates/:id/delete", h(&state, templates_web::workflow_template_delete))
        // Project issue templates, on the settings page.
        .post("/:key/settings/templates", h(&state, templates_web::project_template_create))
        .post("/:key/settings/templates/:id", h(&state, templates_web::project_template_update))
        .post("/:key/settings/templates/:id/delete", h(&state, templates_web::project_template_delete))
        // Branches + pull requests.
        .get("/:key/:repo/branches", h(&state, pulls_web::branches_page))
        .get("/:key/:repo/tags", h(&state, pulls_web::tags_page))
        // Releases (5.43) + source archive download. The
        // literal `releases` / `archive` segments win over the
        // repository browser's paths, like `pipelines` does.
        .get("/:key/:repo/archive", h(&state, releases_web::archive_download))
        .get("/:key/:repo/releases", h(&state, releases_web::releases_page))
        .get("/:key/:repo/releases/new", h(&state, releases_web::release_new_page))
        .post("/:key/:repo/releases", h(&state, releases_web::release_create_submit))
        .get("/:key/:repo/releases/id/:rid", h(&state, releases_web::release_detail_by_id))
        .get("/:key/:repo/releases/:tag", h(&state, releases_web::release_detail_by_tag))
        .post("/:key/:repo/releases/:rid/publish", h(&state, releases_web::release_publish_submit))
        .post("/:key/:repo/releases/:rid/delete", h(&state, releases_web::release_delete_submit))
        .get("/:key/:repo/releases/:rid/assets/:aid", h(&state, releases_web::release_asset_download))
        .route(
            "POST",
            "/:key/:repo/releases/:rid/assets",
            RouteOpts { body_limit: 128 * 1024 * 1024, streaming_body: false },
            {
                let s = state.clone();
                move |req: Request| {
                    let s = s.clone();
                    async move { releases_web::release_asset_upload_submit(s, req).await }
                }
            },
        )
        .get("/:key/:repo/pulls", h(&state, pulls_web::pulls_list_page))
        .get("/:key/:repo/pulls/new", h(&state, pulls_web::pulls_new_page))
        .post("/:key/:repo/pulls", h(&state, pulls_web::pulls_create_submit))
        .get("/:key/:repo/pulls/:number", h(&state, pulls_web::pull_detail_page))
        .post("/:key/:repo/pulls/:number/comments", h(&state, pulls_web::pull_comment_submit))
        .post("/:key/:repo/pulls/:number/line_comments", h(&state, pulls_web::pull_line_comment_submit))
        .post("/:key/:repo/pulls/:number/review", h(&state, pulls_web::pull_review_submit))
        .post("/:key/:repo/pulls/:number/merge", h(&state, pulls_web::pull_merge_submit))
        .post("/:key/:repo/pulls/:number/close", h(&state, pulls_web::pull_close_submit))
        .post("/:key/:repo/pulls/:number/reopen", h(&state, pulls_web::pull_reopen_submit))
        .post("/:key/:repo/pulls/:number/delete-branch", h(&state, pulls_web::pull_delete_branch_submit))
        .post("/:key/:repo/pulls/:number/reviewers", h(&state, pulls_web::pull_reviewer_add))
        .post("/:key/:repo/pulls/:number/reviewers/delete", h(&state, pulls_web::pull_reviewer_remove))
        .post("/:key/:repo/pulls/:number/draft", h(&state, pulls_web::pull_draft_submit))
        .post("/:key/:repo/pulls/:number/ready", h(&state, pulls_web::pull_ready_submit))
        .post("/:key/:repo/pulls/:number/auto-merge", h(&state, pulls_web::pull_auto_merge_arm))
        .post("/:key/:repo/pulls/:number/auto-merge/cancel", h(&state, pulls_web::pull_auto_merge_cancel))
        // CI/CD pipelines. The literal `pipelines`
        // segment wins over the repository browser's tree paths.
        // The project-level list (all repositories of the
        // project) sits at /:key/pipelines; its literal segment
        // wins over /:key/:repo the same way.
        .get("/:key/pipelines", h(&state, hayatama_web::project_pipelines_page))
        .get("/:key/:repo/pipelines", h(&state, hayatama_web::pipelines_page))
        .post("/:key/:repo/pipelines", h(&state, hayatama_web::pipeline_manual_run))
        .get("/:key/:repo/pipelines/:number", h(&state, hayatama_web::pipeline_detail_page))
        .post("/:key/:repo/pipelines/:number/rerun", h(&state, hayatama_web::pipeline_rerun_submit))
        .post("/:key/:repo/pipelines/:number/cancel", h(&state, hayatama_web::pipeline_cancel_submit))
        .get("/:key/:repo/pipelines/:number/jobs/:job_id/log", h(&state, hayatama_web::job_log_page))
        .get("/:key/:repo/pipelines/:number/artifacts/:artifact_id", h(&state, hayatama_web::artifact_download))
        // Time entries.
        .get("/:key/time_entries", h(&state, issues_web::time_report_page))
        .get("/:key/time_entries/sheet", h(&state, issues_web::timesheet_page))
        .get("/:key/time_entries/sheet.csv", h(&state, issues_web::timesheet_csv))
        .post("/:key/issues/:number/time_entries", h(&state, issues_web::create_time_entry_submit))
        .get("/:key/issues/:number/time_entries/:entry_id/edit", h(&state, issues_web::edit_time_entry_page))
        .post("/:key/issues/:number/time_entries/:entry_id/update", h(&state, issues_web::update_time_entry_submit))
        .post("/:key/issues/:number/time_entries/:entry_id/delete", h(&state, issues_web::delete_time_entry_submit))
        .post("/:key/issues/:number/comments/:comment_id/delete", h(&state, issues_web::delete_issue_comment_submit))
        .get("/:key/issues/:number/comments/:comment_id/edit", h(&state, issues_web::edit_issue_comment_page))
        .post("/:key/issues/:number/comments/:comment_id/update", h(&state, issues_web::edit_issue_comment_submit))
        // Wiki + cross search. Registered before the repo
        // browser so `/:key/wiki/...` wins over `/:key/:repo/...` on
        // literal-count ties.
        .get("/:key/wiki", h(&state, wiki_web::wiki_index_page))
        .get("/:key/wiki/new", h(&state, wiki_web::wiki_new_page))
        .post("/:key/wiki", h(&state, wiki_web::wiki_create_submit))
        .get("/:key/wiki/:title", h(&state, wiki_web::wiki_view_page))
        .get("/:key/wiki/:title/edit", h(&state, wiki_web::wiki_edit_page))
        .post("/:key/wiki/:title/update", h(&state, wiki_web::wiki_update_submit))
        .get("/:key/wiki/:title/history", h(&state, wiki_web::wiki_history_page))
        .get("/:key/wiki/:title/v/:version", h(&state, wiki_web::wiki_version_page))
        .get("/:key/wiki/:title/diff", h(&state, wiki_web::wiki_diff_page))
        .post("/:key/wiki/:title/rollback", h(&state, wiki_web::wiki_rollback_submit))
        .post("/:key/wiki/:title/delete", h(&state, wiki_web::wiki_delete_submit))
        .post("/:key/wiki/:title/restore", h(&state, wiki_web::wiki_restore_submit))
        .route(
            "POST",
            "/:key/wiki/:title/attachments",
            RouteOpts { body_limit: 12 * 1024 * 1024, streaming_body: false },
            {
                let s = state.clone();
                move |req: Request| {
                    let s = s.clone();
                    async move { wiki_web::upload_attachment_submit(s, req).await }
                }
            },
        )
        .get("/:key/wiki/:title/attachments/:aid", h(&state, wiki_web::serve_attachment))
        .post("/:key/wiki/:title/attachments/:aid/delete", h(&state, wiki_web::delete_attachment_submit))
        // Knowledge base: categories and versioned
        // articles, separate from the Wiki. Registered with the
        // wiki routes so the literal /kb/... paths win over the
        // repository browser below.
        .get("/:key/kb", h(&state, sukunabikona_web::kb_index))
        .get("/:key/kb/categories/new", h(&state, sukunabikona_web::kb_category_new_form))
        .post("/:key/kb/categories", h(&state, sukunabikona_web::kb_category_create))
        .get("/:key/kb/categories/:id", h(&state, sukunabikona_web::kb_category_page))
        .get("/:key/kb/categories/:id/edit", h(&state, sukunabikona_web::kb_category_edit_form))
        .post("/:key/kb/categories/:id/update", h(&state, sukunabikona_web::kb_category_update))
        .post("/:key/kb/categories/:id/delete", h(&state, sukunabikona_web::kb_category_delete))
        .get("/:key/kb/articles/new", h(&state, sukunabikona_web::kb_article_new_form))
        .post("/:key/kb/articles", h(&state, sukunabikona_web::kb_article_create))
        .get("/:key/kb/articles/:id", h(&state, sukunabikona_web::kb_article_page))
        .get("/:key/kb/articles/:id/edit", h(&state, sukunabikona_web::kb_article_edit_form))
        .post("/:key/kb/articles/:id/update", h(&state, sukunabikona_web::kb_article_update))
        .get("/:key/kb/articles/:id/history", h(&state, sukunabikona_web::kb_article_history))
        .get("/:key/kb/articles/:id/v/:version", h(&state, sukunabikona_web::kb_article_version_page))
        .post("/:key/kb/articles/:id/rollback", h(&state, sukunabikona_web::kb_article_rollback))
        .get("/:key/search", h(&state, wiki_web::search_page))
        .get("/:key/:repo/delete", h(&state, web::repo_delete_page))
        .post("/:key/:repo/delete", h(&state, web::repo_delete_submit))
        .post("/:key/:repo/rescan-refs", h(&state, web::repo_rescan_refs_submit))
        .get("/:key/:repo/fork", h(&state, web::repo_fork_page))
        .post("/:key/:repo/fork", h(&state, web::repo_fork_submit))
        .get("/:key/:repo/forks", h(&state, web::repo_forks_page))
        .get("/:key/:repo/sync", h(&state, web::repo_sync_page))
        .post("/:key/:repo/sync-upstream", h(&state, web::repo_sync_submit))
        .get("/:key/:repo/search", h(&state, web::code_search_page))
        .get("/:key/:repo/raw", h(&state, web::raw_file))
        .get("/:key/:repo/blame", h(&state, web::blame_page))
        .get("/:key/:repo", h(&state, web::repo_home))
        .get("/:key/:repo/tree", h(&state, web::tree_page))
        .get("/:key/:repo/blob", h(&state, web::blob_page))
        // Blob line comments: anchored to the commit
        // the blob page resolved the ref to.
        .post("/:key/:repo/blob/comments", h(&state, web::blob_comment_submit))
        .post("/:key/:repo/blob/comments/:id/delete", h(&state, web::blob_comment_delete))
        .get("/:key/:repo/commits", h(&state, web::commits_page))
        .get("/:key/:repo/commit/:sha", h(&state, web::commit_page))
}

fn bootstrap_admin_from_env(state: &AppState) {
    let (Ok(login), Ok(password)) = (
        std::env::var("OKUNINUSHI_ADMIN_USER"),
        std::env::var("OKUNINUSHI_ADMIN_PASSWORD"),
    ) else {
        return;
    };
    let conn = state.db.lock().unwrap();
    match db::user_count(&conn) {
        Ok(0) => match futsunushi::hash_password(&password) {
            Ok(hash) => {
                let display = format!("{login} (admin)");
                match db::create_user(&conn, &login, &display, &hash, true) {
                    Ok(_) => println!("okuninushi: created initial admin user '{login}' from environment"),
                    Err(e) => eprintln!("okuninushi: failed to create admin user: {e}"),
                }
            }
            Err(e) => eprintln!("okuninushi: failed to hash admin password: {e}"),
        },
        Ok(_) => {}
        Err(e) => eprintln!("okuninushi: user count check failed: {e}"),
    }
}

async fn serve() -> Result<(), String> {
    let config = load_config();
    std::fs::create_dir_all(&config.repos_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&config.attachments_dir).map_err(|e| e.to_string())?;
    // Mark the data directory as in use so `okuninushi backup` can
    // refuse to run against a live server (see backup.rs).
    ukemochi::write_lock(&config.data_dir)?;
    let data_dir = config.data_dir.clone();
    let result = serve_inner(config).await;
    ukemochi::remove_lock(&data_dir);
    result
}

async fn serve_inner(config: Config) -> Result<(), String> {
    let bind = config.bind.clone();
    let state = AppState::new(config)?;
    bootstrap_admin_from_env(&state);
    // CI log retention: sweep expired log files at
    // startup; runner polling repeats it at most hourly.
    hayatama::cleanup_old_logs(&state.config.data_dir);
    sarutahiko::init(state.clone());
    kotoshironushi_hooks::init(state.clone());
    themes::init(&state);
    let router = build_router(state);
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|e| format!("bind {bind}: {e}"))?;
    println!("okuninushi: listening on http://{bind}");
    kunitokotachi::serve(listener, router)
        .await
        .map_err(|e| e.to_string())
}

fn create_admin_cli(args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        return Err("usage: okuninushi create-admin <login> <password> [display name]".to_string());
    }
    let login = &args[0];
    let password = &args[1];
    let display = args.get(2).cloned().unwrap_or_else(|| login.clone());
    if !futsunushi::valid_slug(login) {
        return Err("invalid login format".to_string());
    }
    if password.len() < 8 {
        return Err("password must be at least 8 characters".to_string());
    }
    let config = load_config();
    let state = AppState::new(config)?;
    let hash = futsunushi::hash_password(password)?;
    let conn = state.db.lock().unwrap();
    if db::user_by_login(&conn, login).map_err(|e| e.to_string())?.is_some() {
        return Err(format!("user '{login}' already exists"));
    }
    let uid = db::create_user(&conn, &login, &display, &hash, true).map_err(|e| e.to_string())?;
    // Honour the forced-password-change site setting
    // for CLI-created accounts too.
    let _ = db::flag_password_change_if_enforced(&conn, uid, false);
    println!("okuninushi: created admin user '{login}'");
    Ok(())
}

/// Add `user_id` to the project named `project_key` with `role`
/// (shared by create-ai-user --project and add-project-member).
fn add_member_by_key(
    conn: &db::Connection,
    user_id: i64,
    login: &str,
    project_key: &str,
    role: &str,
) -> Result<(), String> {
    if !["admin", "developer", "viewer"].contains(&role) {
        return Err(format!(
            "invalid role '{role}' (expected admin, developer or viewer)"
        ));
    }
    let project = db::project_by_key(conn, project_key)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("project '{project_key}' not found"))?;
    db::add_member(conn, project.id, user_id, role).map_err(|e| e.to_string())?;
    println!(
        "okuninushi: added '{login}' to project '{project_key}' as {role}"
    );
    Ok(())
}

/// Create an AI account (users.is_ai = true) plus its first API token.
/// The account gets a random, never-printed password: it is meant to
/// authenticate with the API token (REST + git Basic auth), not the
/// login form. The token is printed exactly once, like the web UI.
///
/// `--project <key>` also adds the new
/// account as a developer member of that project: without a
/// membership the API answers the worker with the existence-hiding
/// 404, which used to be hard to diagnose. The project is resolved
/// before anything is created, so a bad key fails the whole command.
fn create_ai_user_cli(args: &[String]) -> Result<(), String> {
    // Split the optional --project flag from the positional args.
    let mut positional: Vec<String> = Vec::new();
    let mut project_key: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--project" {
            let key = it
                .next()
                .ok_or_else(|| "usage: --project requires a project key".to_string())?;
            project_key = Some(key.clone());
        } else {
            positional.push(a.clone());
        }
    }
    if positional.is_empty() {
        return Err(
            "usage: okuninushi create-ai-user <login> [display name] [--project <key>]"
                .to_string(),
        );
    }
    let login = &positional[0];
    let display = positional
        .get(1)
        .cloned()
        .unwrap_or_else(|| format!("{login} (AI)"));
    if !futsunushi::valid_slug(login) {
        return Err("invalid login format".to_string());
    }
    let config = load_config();
    let state = AppState::new(config)?;
    let conn = state.db.lock().unwrap();
    if db::user_by_login(&conn, login).map_err(|e| e.to_string())?.is_some() {
        return Err(format!("user '{login}' already exists"));
    }
    if let Some(key) = &project_key {
        if db::project_by_key(&conn, key).map_err(|e| e.to_string())?.is_none() {
            return Err(format!("project '{key}' not found"));
        }
    }
    let hash = futsunushi::hash_password(&futsunushi::random_token())?;
    let uid = db::create_ai_user(&conn, login, &display, &hash).map_err(|e| e.to_string())?;
    let raw = format!("okuninushi_{}", futsunushi::random_token());
    db::create_api_token(&conn, uid, "ai-worker", &futsunushi::sha256_hex(&raw), "")
        .map_err(|e| e.to_string())?;
    println!("okuninushi: created AI user '{login}' (id {uid})");
    if let Some(key) = &project_key {
        add_member_by_key(&conn, uid, login, key, "developer")?;
    }
    println!("API token (shown once — store it in the AI worker config):");
    println!("{raw}");
    Ok(())
}

/// Register a CI runner from the CLI — the operator-side
/// counterpart of the /admin/runners form, so the installer can
/// register the runner it just placed without a browser session.
/// The raw token is printed exactly once, like the web UI. Every
/// `--project <key>` restricts the runner to that project;
/// all keys are resolved before anything is created, so a bad
/// key fails the whole command. `created_by` is the first active
/// site admin (the account the installer bootstraps); when no admin
/// exists the command fails instead of recording a bogus creator.
fn create_runner_cli(args: &[String]) -> Result<(), String> {
    let mut positional: Vec<String> = Vec::new();
    let mut description = String::new();
    let mut project_keys: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--project" => {
                let key = it
                    .next()
                    .ok_or_else(|| "usage: --project requires a project key".to_string())?;
                project_keys.push(key.clone());
            }
            "--description" => {
                let text = it
                    .next()
                    .ok_or_else(|| "usage: --description requires a text".to_string())?;
                description = text.clone();
            }
            _ => positional.push(a.clone()),
        }
    }
    if positional.len() != 1 {
        return Err(
            "usage: okuninushi create-runner <name> [--description <text>] [--project <key>]..."
                .to_string(),
        );
    }
    let name = &positional[0];
    if name.is_empty() || name.chars().count() > 64 {
        return Err("runner name must be 1..=64 characters".to_string());
    }
    if description.chars().count() > 200 {
        return Err("runner description must be at most 200 characters".to_string());
    }
    let config = load_config();
    let state = AppState::new(config)?;
    let conn = state.db.lock().unwrap();
    if db::list_hayatamas(&conn)
        .map_err(|e| e.to_string())?
        .iter()
        .any(|r| r.name == *name)
    {
        return Err(format!("runner '{name}' already exists"));
    }
    let mut project_ids: Vec<i64> = Vec::new();
    for key in &project_keys {
        let project = db::project_by_key(&conn, key)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("project '{key}' not found"))?;
        if !project_ids.contains(&project.id) {
            project_ids.push(project.id);
        }
    }
    let created_by = db::list_users(&conn)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|u| u.is_admin && db::user_is_active(&conn, u.id).unwrap_or(false))
        .map(|u| u.id)
        .ok_or_else(|| "no active site admin exists; create one first".to_string())?;
    let raw = format!("okuninushi-ci_{}", futsunushi::random_token());
    let runner_id = db::create_hayatama(
        &conn,
        name,
        &description,
        &futsunushi::sha256_hex(&raw),
        created_by,
    )
    .map_err(|e| e.to_string())?;
    if !project_ids.is_empty() {
        db::set_hayatama_project_scope(&conn, runner_id, &project_ids)
            .map_err(|e| e.to_string())?;
    }
    println!("okuninushi: created CI runner '{name}' (id {runner_id})");
    if project_ids.is_empty() {
        println!(
            "okuninushi: runner '{name}' is not restricted to any project (it may claim jobs from all projects)"
        );
    } else {
        println!(
            "okuninushi: runner '{name}' is restricted to project(s): {}",
            project_keys.join(", ")
        );
    }
    println!("Runner token (shown once — store it in the runner token file):");
    println!("{raw}");
    Ok(())
}

/// Add an existing user (AI or human) to a project from the CLI
/// — the operator-side counterpart of
/// the project settings member form, for the case where the AI
/// worker already exists but was never made a member of the project
/// it should work on (its API calls then answer 404; see api.rs
/// `not_found_or_not_member`).
fn add_project_member_cli(args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        return Err(
            "usage: okuninushi add-project-member <login> <project key> [role]".to_string(),
        );
    }
    let login = &args[0];
    let project_key = &args[1];
    let role = args.get(2).map(|s| s.as_str()).unwrap_or("developer");
    let config = load_config();
    let state = AppState::new(config)?;
    let conn = state.db.lock().unwrap();
    let user = db::user_by_login(&conn, login)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("user '{login}' not found"))?;
    add_member_by_key(&conn, user.id, login, project_key, role)
}

/// Fill missing standard status transitions for every tracker
/// — the CLI counterpart of
/// the workflow page's fill button, for operators who fix a
/// migrated instance without opening the web UI. Prints one line
/// per tracker with the number of transitions added, so the
/// result (which trackers were repaired, and by how much) is
/// visible at a glance. Safe to re-run: a complete tracker
/// reports 0.
fn fill_standard_transitions_cli() -> Result<(), String> {
    let config = load_config();
    let state = AppState::new(config)?;
    let conn = state.db.lock().unwrap();
    let results = db::fill_standard_transitions(&conn).map_err(|e| e.to_string())?;
    let mut total = 0usize;
    for (tracker, added) in &results {
        total += added;
        let now = db::list_transitions(&conn, tracker.id)
            .map(|v| v.len())
            .unwrap_or(0);
        println!(
            "okuninushi: tracker '{}' (id {}): added {} transition(s), now {}",
            tracker.name, tracker.id, added, now
        );
    }
    println!("okuninushi: fill complete: {total} transition(s) added");
    Ok(())
}

/// Print the authorized_keys content for sshd's AuthorizedKeysCommand
/// (Git over SSH, DESIGN.md 5.1; setup in README.md).
fn ssh_authorized_keys_cli() -> Result<(), String> {
    let state = AppState::new(load_config())?;
    print!("{}", ssh::authorized_keys(&state)?);
    Ok(())
}

/// The forced command sshd runs for an authenticated key; the
/// process exit code is the git operation's result.
fn ssh_shell_cli(args: &[String]) -> i32 {
    let Some(login) = args.first() else {
        eprintln!("usage: okuninushi ssh-shell <login>");
        return 2;
    };
    match AppState::new(load_config()) {
        Ok(state) => ssh::ssh_shell(&state, login),
        Err(e) => {
            eprintln!("okuninushi: error: {e}");
            1
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(|s| s.as_str()) {
        Some("create-admin") => create_admin_cli(&args[1..]),
        Some("create-ai-user") => create_ai_user_cli(&args[1..]),
        Some("create-runner") => create_runner_cli(&args[1..]),
        Some("add-project-member") => add_project_member_cli(&args[1..]),
        Some("fill-standard-transitions") => fill_standard_transitions_cli(),
        Some("ssh-authorized-keys") => ssh_authorized_keys_cli(),
        Some("ssh-shell") => std::process::exit(ssh_shell_cli(&args[1..])),
        Some("backup") => ukemochi::run_cli(&args[1..], &load_config()),
        Some("rescan-refs") => rescan::run_cli(&args[1..], &load_config()),
        Some("repo-move") => repo_move::run_cli(&args[1..], &load_config()),
        Some("export") => export::run_cli(&args[1..], &load_config()),
        Some("serve") | None => serve().await,
        Some(other) => Err(format!("unknown subcommand: {other}")),
    };
    if let Err(e) = result {
        eprintln!("okuninushi: error: {e}");
        std::process::exit(1);
    }
}
