//! CI web pages (DESIGN.md 5.10): the pipeline list / detail / job
//! log pages, the PR checks section (rendered inside the merge
//! box), the commit status badges, the project-settings CI
//! sections (variables + per-repo CI-required flag) and the site
//! admin runner page.
//!
//! The trust model is stated on the admin page itself: registering
//! a runner is like installing a plugin — CI executes arbitrary
//! shell code from anyone who can push a `.okuninushi-ci.yml`, on the
//! runner's host.

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::hayatama;
use crate::db::{self, CiPipeline, Project, PullRequest, Repository, User};
use crate::git_ops;
use crate::i18n;
use crate::web::{self, esc};
use crate::AppState;

// ---------------------------------------------------------------- shared bits

struct Ctx {
    user: User,
    project: Project,
    role: String,
    repo: Repository,
    disk: std::path::PathBuf,
    csrf: String,
}

fn load(state: &AppState, req: &Request) -> Result<Ctx, Response> {
    let user = web::require_user(state, &req.headers)?;
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let (project, role) = match web::load_project_for(state, &user, &key) {
        Some(pr) => pr,
        None => {
            return Err(web::moved_repo_response(state, req, &user, &key, &repo_name));
        }
    };
    let repo = {
        let conn = state.db.lock().unwrap();
        db::repo_by_name(&conn, project.id, &repo_name)
            .ok()
            .flatten()
    };
    let repo = match repo {
        Some(r) => r,
        None => {
            return Err(web::moved_repo_response(
                state, req, &user, &key, &repo_name,
            ));
        }
    };
    let disk = state.config.repos_dir.join(&repo.disk_path);
    Ok(Ctx {
        user,
        project,
        role,
        repo,
        disk,
        csrf: futsunushi::csrf_token(&req.headers),
    })
}

fn can_write(role: &str) -> bool {
    role == "admin" || role == "developer"
}

fn header(ctx: &Ctx) -> String {
    let lang = &ctx.user.locale;
    format!(
        "<h1><a href=\"/{}\">{}</a> / <a href=\"/{}/{}\">{}</a></h1>\
         <p><a href=\"/{}/{}\">{}</a> · <a href=\"/{}/{}/commits\">{}</a> · \
         <a href=\"/{}/{}/branches\">{}</a> · <a href=\"/{}/{}/pulls\">{}</a> · \
         <a href=\"/{}/{}/pipelines\">{}</a> · <a href=\"/{}/{}/search\">{}</a></p>",
        esc(&ctx.project.key),
        esc(&ctx.project.name),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        esc(&ctx.repo.name),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        i18n::t(lang, "repo.tree"),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        i18n::t(lang, "repo.commits"),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        i18n::t(lang, "repo.branches"),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        i18n::t(lang, "repo.pulls"),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        i18n::t(lang, "ci.title"),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        i18n::t(lang, "repo.search")
    )
}

fn crumbs(ctx: &Ctx, tail: Vec<(String, String)>) -> String {
    let mut items = vec![(
        ctx.repo.name.clone(),
        format!("/{}/{}", ctx.project.key, ctx.repo.name),
    )];
    items.extend(tail);
    web::project_crumbs(&ctx.user.locale, &ctx.project, items)
}

/// Status badge used by the pipeline pages, the PR checks section
/// and the commit list/detail badges. Classes live in assets.rs
/// (existing tokens only) with sample-dark overrides in the theme.
pub(crate) fn status_badge(lang: &str, status: &str) -> String {
    let cls = match status {
        "success" => "ci-success",
        "failed" | "error" => "ci-failed",
        "running" => "ci-running",
        "pending" => "ci-pending",
        _ => "ci-muted",
    };
    format!(
        "<span class=\"badge {}\">{}</span>",
        cls,
        esc(&i18n::t(lang, &format!("ci.status.{status}")))
    )
}

/// Human-readable byte size for the artifacts table.
pub(crate) fn fmt_bytes(size: i64) -> String {
    if size < 1024 {
        format!("{size} B")
    } else if size < 1024 * 1024 {
        format!("{:.1} KiB", size as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", size as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) fn fmt_duration(started_at: i64, finished_at: i64) -> String {
    if started_at <= 0 {
        return "—".to_string();
    }
    let end = if finished_at > 0 { finished_at } else { db::now_unix() };
    let secs = (end - started_at).max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn pipeline_url(ctx: &Ctx, number: i64) -> String {
    format!("/{}/{}/pipelines/{}", ctx.project.key, ctx.repo.name, number)
}

fn event_label(lang: &str, p: &CiPipeline) -> String {
    match p.event.as_str() {
        "pull_request" => i18n::tf(lang, "ci.event.pr", &[("number", &p.pr_id.to_string())]),
        "manual" => i18n::t(lang, "ci.event.manual"),
        "schedule" => i18n::t(lang, "ci.event.schedule"),
        _ => i18n::t(lang, "ci.event.push"),
    }
}

fn load_pipeline(ctx: &Ctx, state: &AppState, req: &Request) -> Result<CiPipeline, Response> {
    let number: i64 = req
        .param("number")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    db::ci_pipeline_by_number(&conn, ctx.repo.id, number)
        .ok()
        .flatten()
        .ok_or_else(web::not_found)
}

// ---------------------------------------------------------------- pipeline list

pub async fn pipelines_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let (pipelines, actor_names) = {
        let conn = state.db.lock().unwrap();
        let ps = db::list_ci_pipelines(&conn, ctx.repo.id, 100).unwrap_or_default();
        let mut names = std::collections::HashMap::new();
        for p in &ps {
            if let Ok(Some(u)) = db::user_by_id(&conn, p.actor_id) {
                names.insert(p.actor_id, u.login.clone());
            }
        }
        (ps, names)
    };
    let mut rows = String::new();
    for p in &pipelines {
        let short_sha: String = p.sha.chars().take(8).collect();
        rows.push_str(&format!(
            "<tr><td><a href=\"{}\">#{}</a></td><td>{}</td><td>{}</td><td>{}</td>\
             <td><a href=\"/{}/{}/commit/{}\"><code>{}</code></a></td><td>{}</td><td>{}</td><td>{}</td></tr>",
            pipeline_url(&ctx, p.number),
            p.number,
            status_badge(&lang, &p.status),
            esc(&event_label(&lang, p)),
            esc(&p.ref_name),
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            esc(&p.sha),
            esc(&short_sha),
            esc(actor_names.get(&p.actor_id).map(|s| s.as_str()).unwrap_or("")),
            web::fmt_ts(p.created_at),
            fmt_duration(p.started_at, p.finished_at),
        ));
    }
    let table = if pipelines.is_empty() {
        format!(
            "<div class=\"blankslate\"><p>{}</p><p>{}</p></div>",
            i18n::t(&lang, "ci.empty"),
            i18n::t(&lang, "ci.empty_note")
        )
    } else {
        format!(
            "<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
            i18n::t(&lang, "ci.col.number"),
            i18n::t(&lang, "ci.col.status"),
            i18n::t(&lang, "ci.col.event"),
            i18n::t(&lang, "ci.col.branch"),
            i18n::t(&lang, "ci.col.commit"),
            i18n::t(&lang, "ci.col.actor"),
            i18n::t(&lang, "ci.col.created"),
            i18n::t(&lang, "ci.col.duration"),
            rows
        )
    };
    let manual_form = if can_write(&ctx.role) {
        let branches = git_ops::list_branches(&ctx.disk);
        if branches.is_empty() {
            String::new()
        } else {
            let mut options = String::new();
            for b in &branches {
                let selected = if *b == ctx.repo.default_branch { " selected" } else { "" };
                options.push_str(&format!(
                    "<option value=\"{}\"{}>{}</option>",
                    esc(b),
                    selected,
                    esc(b)
                ));
            }
            format!(
                "<h2>{}</h2><form method=\"post\" action=\"/{}/{}/pipelines\">{}\
                 <p><label>{} <select name=\"ref\">{}</select></label> \
                 <button type=\"submit\">{}</button></p></form>",
                i18n::t(&lang, "ci.manual.title"),
                esc(&ctx.project.key),
                esc(&ctx.repo.name),
                web::csrf_field(&ctx.csrf),
                i18n::t(&lang, "ci.manual.branch"),
                options,
                i18n::t(&lang, "ci.manual.run")
            )
        }
    } else {
        String::new()
    };
    let notice = match req.query_get("notice") {
        Some("created") => format!(
            "<div class=\"notice\"><p>{}</p></div>",
            i18n::t(&lang, "ci.manual.created")
        ),
        Some("no_config") => format!(
            "<p class=\"err\" role=\"alert\">{}</p>",
            i18n::t(&lang, "ci.manual.no_config")
        ),
        Some("no_jobs") => format!(
            "<p class=\"err\" role=\"alert\">{}</p>",
            i18n::t(&lang, "ci.manual.no_jobs")
        ),
        _ => String::new(),
    };
    let sidebar = web::project_sidebar(&state, &lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}{}{}{}",
        crumbs(
            &ctx,
            vec![(
                i18n::t(&lang, "ci.title"),
                format!("/{}/{}/pipelines", ctx.project.key, ctx.repo.name),
            )],
        ),
        header(&ctx),
        notice,
        table,
        manual_form
    );
    web::page_project(&i18n::t(&lang, "ci.title"), Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

/// Project-level pipeline list (DESIGN.md 5.41): every pipeline
/// of every repository in the project, newest first, with the
/// runners that claimed its jobs — the cross-repository answer to
/// "what happened to CI" that the per-repository list cannot give.
pub async fn project_pipelines_page(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match web::load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return web::not_found(),
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = user.locale.clone();
    let (pipelines, repo_names, actor_names, runner_names) = {
        let conn = state.db.lock().unwrap();
        let ps = db::list_ci_pipelines_for_project(&conn, project.id, 100)
            .unwrap_or_default();
        let repo_names: std::collections::HashMap<i64, String> =
            db::repos_for_project(&conn, project.id)
                .unwrap_or_default()
                .iter()
                .map(|r| (r.id, r.name.clone()))
                .collect();
        let runner_names: std::collections::HashMap<i64, String> =
            db::list_hayatamas(&conn)
                .unwrap_or_default()
                .iter()
                .map(|r| (r.id, r.name.clone()))
                .collect();
        let mut actors = std::collections::HashMap::new();
        for p in &ps {
            if let Ok(Some(u)) = db::user_by_id(&conn, p.actor_id) {
                actors.insert(p.actor_id, u.login.clone());
            }
        }
        (ps, repo_names, actors, runner_names)
    };
    // Which runners claimed each pipeline's jobs (names in job
    // order, duplicates removed). Needs its own lock pass because
    // it reads ci_jobs per pipeline.
    let pipeline_runners: std::collections::HashMap<i64, Vec<String>> = {
        let conn = state.db.lock().unwrap();
        let mut out = std::collections::HashMap::new();
        for p in &pipelines {
            let mut names: Vec<String> = Vec::new();
            if let Ok(jobs) = db::list_ci_jobs(&conn, p.id) {
                for j in &jobs {
                    if j.runner_id > 0 {
                        if let Some(n) = runner_names.get(&j.runner_id) {
                            if !names.contains(n) {
                                names.push(n.clone());
                            }
                        }
                    }
                }
            }
            out.insert(p.id, names);
        }
        out
    };
    let mut rows = String::new();
    for p in &pipelines {
        let repo_name = repo_names.get(&p.repo_id).cloned().unwrap_or_default();
        let short_sha: String = p.sha.chars().take(8).collect();
        let runners = pipeline_runners
            .get(&p.id)
            .map(|v| v.join(", "))
            .unwrap_or_default();
        let runners = if runners.is_empty() { "—".to_string() } else { runners };
        rows.push_str(&format!(
            "<tr><td><a href=\"/{}/{}/pipelines\">{}</a></td>\
             <td><a href=\"/{}/{}/pipelines/{}\">#{}</a></td><td>{}</td><td>{}</td><td>{}</td>\
             <td><a href=\"/{}/{}/commit/{}\"><code>{}</code></a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&project.key),
            esc(&repo_name),
            esc(&repo_name),
            esc(&project.key),
            esc(&repo_name),
            p.number,
            p.number,
            status_badge(&lang, &p.status),
            esc(&event_label(&lang, p)),
            esc(&p.ref_name),
            esc(&project.key),
            esc(&repo_name),
            esc(&p.sha),
            esc(&short_sha),
            esc(&runners),
            esc(actor_names.get(&p.actor_id).map(|s| s.as_str()).unwrap_or("")),
            web::fmt_ts(p.created_at),
            fmt_duration(p.started_at, p.finished_at),
        ));
    }
    let table = if pipelines.is_empty() {
        format!(
            "<div class=\"blankslate\"><p>{}</p><p>{}</p></div>",
            i18n::t(&lang, "ci.empty"),
            i18n::t(&lang, "ci.empty_note")
        )
    } else {
        format!(
            "<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
            i18n::t(&lang, "ci.col.repo"),
            i18n::t(&lang, "ci.col.number"),
            i18n::t(&lang, "ci.col.status"),
            i18n::t(&lang, "ci.col.event"),
            i18n::t(&lang, "ci.col.branch"),
            i18n::t(&lang, "ci.col.commit"),
            i18n::t(&lang, "ci.col.runner"),
            i18n::t(&lang, "ci.col.actor"),
            i18n::t(&lang, "ci.col.created"),
            i18n::t(&lang, "ci.col.duration"),
            rows
        )
    };
    let crumbs = web::project_crumbs(
        &lang,
        &project,
        vec![(
            i18n::t(&lang, "ci.title"),
            format!("/{}/pipelines", project.key),
        )],
    );
    let sidebar = web::project_sidebar(&state, &lang, &project, &role, "pipelines");
    let body = format!("{crumbs}<h1>{}</h1>{table}", i18n::t(&lang, "ci.title"));
    web::page_project(&i18n::t(&lang, "ci.title"), Some(&user), &csrf, &body, sidebar)
}

pub async fn pipeline_manual_run(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let ref_name = {
        let v = web::field(&form, "ref");
        let v = v.trim().to_string();
        if v.is_empty() {
            ctx.repo.default_branch.clone()
        } else {
            v
        }
    };
    let list_url = format!("/{}/{}/pipelines", ctx.project.key, ctx.repo.name);
    let Some(sha) = git_ops::branch_tip(&ctx.disk, &ref_name) else {
        return web::redirect(&format!("{list_url}?notice=no_config"));
    };
    let (yaml, cfg) = match hayatama::read_config_at(&ctx.disk, &sha) {
        hayatama::ConfigRead::Missing => {
            return web::redirect(&format!("{list_url}?notice=no_config"));
        }
        hayatama::ConfigRead::Invalid(message) => {
            let conn = state.db.lock().unwrap();
            let yaml = hayatama::read_config_blob(&ctx.disk, &sha)
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default();
            let created = db::create_ci_pipeline(
                &conn, ctx.project.id, ctx.repo.id, 0, "manual", &ref_name, &sha,
                "error", &message, &yaml, ctx.user.id,
            );
            return match created {
                Ok(p) => web::redirect(&pipeline_url(&ctx, p.number)),
                Err(_) => web::redirect(&format!("{list_url}?notice=no_config")),
            };
        }
        hayatama::ConfigRead::Ok(y, c) => (y, c),
    };
    match hayatama::create_pipeline_from_config(
        &state, &ctx.project, &ctx.repo, &ctx.disk, "manual", &ref_name, &sha, 0, ctx.user.id, &yaml, &cfg,
    ) {
        Some(p) => web::redirect(&pipeline_url(&ctx, p.number)),
        None => web::redirect(&format!("{list_url}?notice=no_jobs")),
    }
}

// ---------------------------------------------------------------- pipeline detail

pub async fn pipeline_detail_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let pipeline = match load_pipeline(&ctx, &state, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let (jobs, actor_login, artifacts) = {
        let conn = state.db.lock().unwrap();
        let jobs = db::list_ci_jobs(&conn, pipeline.id).unwrap_or_default();
        let actor = db::user_by_id(&conn, pipeline.actor_id)
            .ok()
            .flatten()
            .map(|u| u.login)
            .unwrap_or_default();
        let artifacts = db::list_ci_artifacts(&conn, pipeline.id).unwrap_or_default();
        (jobs, actor, artifacts)
    };
    let short_sha: String = pipeline.sha.chars().take(8).collect();
    let mut meta = format!(
        "<table class=\"attrs\">\
         <tr><th>{}</th><td>{}</td></tr>\
         <tr><th>{}</th><td>{}</td></tr>\
         <tr><th>{}</th><td>{}</td></tr>\
         <tr><th>{}</th><td><a href=\"/{}/{}/commit/{}\"><code>{}</code></a></td></tr>\
         <tr><th>{}</th><td>{}</td></tr>\
         <tr><th>{}</th><td>{}</td></tr>\
         <tr><th>{}</th><td>{}</td></tr></table>",
        i18n::t(&lang, "ci.col.status"),
        status_badge(&lang, &pipeline.status),
        i18n::t(&lang, "ci.col.event"),
        esc(&event_label(&lang, &pipeline)),
        i18n::t(&lang, "ci.col.branch"),
        esc(&pipeline.ref_name),
        i18n::t(&lang, "ci.col.commit"),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        esc(&pipeline.sha),
        esc(&short_sha),
        i18n::t(&lang, "ci.col.actor"),
        esc(&actor_login),
        i18n::t(&lang, "ci.col.created"),
        web::fmt_ts(pipeline.created_at),
        i18n::t(&lang, "ci.col.duration"),
        fmt_duration(pipeline.started_at, pipeline.finished_at),
    );
    if !pipeline.message.is_empty() {
        meta.push_str(&format!(
            "<p class=\"err\" role=\"alert\">{}</p>",
            esc(&pipeline.message)
        ));
    }
    // Jobs grouped by stage, in pipeline order.
    let mut stage_order: Vec<String> = Vec::new();
    for j in &jobs {
        if !stage_order.contains(&j.stage) {
            stage_order.push(j.stage.clone());
        }
    }
    let mut jobs_html = String::new();
    for stage in &stage_order {
        jobs_html.push_str(&format!("<h3>{}</h3>", esc(stage)));
        jobs_html.push_str("<div class=\"tbl-wrap\"><table class=\"list\"><tr>");
        jobs_html.push_str(&format!(
            "<th>{}</th><th>{}</th><th>{}</th><th>{}</th><th></th></tr>",
            i18n::t(&lang, "ci.col.job"),
            i18n::t(&lang, "ci.col.status"),
            i18n::t(&lang, "ci.col.duration"),
            i18n::t(&lang, "ci.col.exit_code"),
        ));
        for j in jobs.iter().filter(|j| &j.stage == stage) {
            let exit = if j.exit_code < 0 {
                "—".to_string()
            } else {
                j.exit_code.to_string()
            };
            let log_link = if j.log_bytes > 0 || j.status == "running" {
                format!(
                    "<a href=\"{}/jobs/{}/log\">{}</a>",
                    pipeline_url(&ctx, pipeline.number),
                    j.id,
                    i18n::t(&lang, "ci.log.title")
                )
            } else {
                String::new()
            };
            jobs_html.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(&j.name),
                status_badge(&lang, &j.status),
                fmt_duration(j.started_at, j.finished_at),
                exit,
                log_link
            ));
        }
        jobs_html.push_str("</table></div>");
    }
    // Artifacts: files the jobs uploaded, grouped under
    // a heading with one download link per file.
    let artifacts_html = if artifacts.is_empty() {
        String::new()
    } else {
        let job_name = |job_id: i64| {
            jobs.iter()
                .find(|j| j.id == job_id)
                .map(|j| j.name.clone())
                .unwrap_or_default()
        };
        let mut rows = String::new();
        for a in &artifacts {
            let expires = if a.expires_at > 0 {
                web::fmt_ts(a.expires_at)
            } else {
                "—".to_string()
            };
            rows.push_str(&format!(
                "<tr><td>{}</td><td><a href=\"{}/artifacts/{}\">{}</a></td><td>{}</td><td>{}</td></tr>",
                esc(&job_name(a.job_id)),
                pipeline_url(&ctx, pipeline.number),
                a.id,
                esc(&a.name),
                fmt_bytes(a.size),
                esc(&expires),
            ));
        }
        format!(
            "<h3>{}</h3><div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
            i18n::t(&lang, "ci.artifacts.title"),
            i18n::t(&lang, "ci.col.job"),
            i18n::t(&lang, "ci.artifacts.col.name"),
            i18n::t(&lang, "ci.artifacts.col.size"),
            i18n::t(&lang, "ci.artifacts.col.expires"),
            rows
        )
    };
    let config_fold = if pipeline.config_yaml.is_empty() {
        String::new()
    } else {
        format!(
            "<details><summary>{}</summary><pre>{}</pre></details>",
            i18n::t(&lang, "ci.config_snapshot"),
            esc(&pipeline.config_yaml)
        )
    };
    let actions = if can_write(&ctx.role) {
        let mut out = String::from("<div class=\"btn-row\">");
        out.push_str(&format!(
            "<form method=\"post\" action=\"{}/rerun\">{}\
             <p><button type=\"submit\">{}</button></p></form>",
            pipeline_url(&ctx, pipeline.number),
            web::csrf_field(&ctx.csrf),
            i18n::t(&lang, "ci.rerun")
        ));
        if matches!(pipeline.status.as_str(), "pending" | "running") {
            out.push_str(&format!(
                "<form method=\"post\" action=\"{}/cancel\">{}\
                 <p><button type=\"submit\">{}</button></p></form>",
                pipeline_url(&ctx, pipeline.number),
                web::csrf_field(&ctx.csrf),
                i18n::t(&lang, "ci.cancel")
            ));
        }
        out.push_str("</div>");
        out
    } else {
        String::new()
    };
    let sidebar = web::project_sidebar(&state, &lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}<h2>{}</h2>{}{}{}{}{}",
        crumbs(
            &ctx,
            vec![
                (
                    i18n::t(&lang, "ci.title"),
                    format!("/{}/{}/pipelines", ctx.project.key, ctx.repo.name),
                ),
                (
                    format!("#{}", pipeline.number),
                    pipeline_url(&ctx, pipeline.number),
                ),
            ],
        ),
        header(&ctx),
        i18n::tf(&lang, "ci.detail.title", &[("number", &pipeline.number.to_string())]),
        meta,
        jobs_html,
        artifacts_html,
        config_fold,
        actions
    );
    web::page_project(&i18n::t(&lang, "ci.title"), Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

/// Artifact download: GET /:key/:repo/pipelines/:number/artifacts/:artifact_id
/// The `load` function enforces project membership, and the artifact
/// must belong to this pipeline.
pub async fn artifact_download(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let pipeline = match load_pipeline(&ctx, &state, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let artifact_id: i64 = req
        .param("artifact_id")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())
        .unwrap_or(0);
    let artifact = {
        let conn = state.db.lock().unwrap();
        db::ci_artifact_by_id(&conn, artifact_id)
            .ok()
            .flatten()
            .filter(|a| a.pipeline_id == pipeline.id)
    };
    let Some(artifact) = artifact else {
        return web::not_found();
    };
    let path = hayatama::artifact_abs_path(
        &state.config.data_dir,
        pipeline.id,
        artifact.job_id,
        &artifact.name,
    );
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return web::not_found(),
    };
    let base = artifact
        .name
        .rsplit('/')
        .next()
        .unwrap_or("artifact")
        .replace('"', "_");
    Response::bytes(200, "application/octet-stream", bytes).header(
        "content-disposition",
        &format!("attachment; filename=\"{base}\""),
    )
}

pub async fn pipeline_rerun_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let orig = match load_pipeline(&ctx, &state, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let list_url = format!("/{}/{}/pipelines", ctx.project.key, ctx.repo.name);
    let (yaml, cfg) = match hayatama::read_config_at(&ctx.disk, &orig.sha) {
        hayatama::ConfigRead::Missing => {
            return web::redirect(&format!("{list_url}?notice=no_config"));
        }
        hayatama::ConfigRead::Invalid(message) => {
            let conn = state.db.lock().unwrap();
            let yaml = hayatama::read_config_blob(&ctx.disk, &orig.sha)
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default();
            let created = db::create_ci_pipeline(
                &conn, ctx.project.id, ctx.repo.id, orig.pr_id, &orig.event,
                &orig.ref_name, &orig.sha, "error", &message, &yaml, ctx.user.id,
            );
            return match created {
                Ok(p) => web::redirect(&pipeline_url(&ctx, p.number)),
                Err(_) => web::redirect(&format!("{list_url}?notice=no_config")),
            };
        }
        hayatama::ConfigRead::Ok(y, c) => (y, c),
    };
    match hayatama::create_pipeline_from_config(
        &state, &ctx.project, &ctx.repo, &ctx.disk, &orig.event, &orig.ref_name, &orig.sha,
        orig.pr_id, ctx.user.id, &yaml, &cfg,
    ) {
        Some(p) => web::redirect(&pipeline_url(&ctx, p.number)),
        None => web::redirect(&format!("{list_url}?notice=no_jobs")),
    }
}

pub async fn pipeline_cancel_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let pipeline = match load_pipeline(&ctx, &state, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::cancel_ci_pipeline(&conn, pipeline.id);
    }
    web::redirect(&pipeline_url(&ctx, pipeline.number))
}

// ---------------------------------------------------------------- job log

pub async fn job_log_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let pipeline = match load_pipeline(&ctx, &state, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let job_id: i64 = req
        .param("job_id")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())
        .unwrap_or(0);
    let job = {
        let conn = state.db.lock().unwrap();
        db::ci_job_by_id(&conn, job_id)
            .ok()
            .flatten()
            .filter(|j| j.pipeline_id == pipeline.id)
    };
    let Some(job) = job else {
        return web::not_found();
    };
    let lang = ctx.user.locale.clone();
    if req.query_get("download").is_some() {
        let content = hayatama::read_log(&state.config.data_dir, pipeline.id, job.id, true, 0);
        return Response::bytes(200, "text/plain; charset=utf-8", content.into_bytes())
            .header(
                "content-disposition",
                &format!(
                    "attachment; filename=\"pipeline-{}-{}.log\"",
                    pipeline.number, job.name
                ),
            );
    }
    let full = req.query_get("full").is_some();
    let content = hayatama::read_log(&state.config.data_dir, pipeline.id, job.id, full, 2000);
    let retention_note = if job.log_bytes > 0 && content.is_empty() {
        format!("<p>{}</p>", i18n::t(&lang, "ci.log.expired"))
    } else {
        String::new()
    };
    let running_note = if job.status == "running" {
        format!(
            "<p>{} <a href=\"{}\">{}</a></p>",
            i18n::t(&lang, "ci.log.running"),
            format!(
                "/{}/{}/pipelines/{}/jobs/{}/log",
                ctx.project.key, ctx.repo.name, pipeline.number, job.id
            ),
            i18n::t(&lang, "ci.log.reload")
        )
    } else {
        String::new()
    };
    let mut links = format!(
        "<p><a href=\"{}?download=1\">{}</a>",
        format!(
            "/{}/{}/pipelines/{}/jobs/{}/log",
            ctx.project.key, ctx.repo.name, pipeline.number, job.id
        ),
        i18n::t(&lang, "ci.log.download")
    );
    if !full {
        links.push_str(&format!(
            " · <a href=\"{}?full=1\">{}</a>",
            format!(
                "/{}/{}/pipelines/{}/jobs/{}/log",
                ctx.project.key, ctx.repo.name, pipeline.number, job.id
            ),
            i18n::t(&lang, "ci.log.full")
        ));
    }
    links.push_str("</p>");
    let sidebar = web::project_sidebar(&state, &lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}<h2>{}</h2><p>{} · {}</p>{}{}{}<pre>{}</pre>",
        crumbs(
            &ctx,
            vec![
                (
                    i18n::t(&lang, "ci.title"),
                    format!("/{}/{}/pipelines", ctx.project.key, ctx.repo.name),
                ),
                (
                    format!("#{}", pipeline.number),
                    pipeline_url(&ctx, pipeline.number),
                ),
                (
                    i18n::t(&lang, "ci.log.title"),
                    format!(
                        "/{}/{}/pipelines/{}/jobs/{}/log",
                        ctx.project.key, ctx.repo.name, pipeline.number, job.id
                    ),
                ),
            ],
        ),
        header(&ctx),
        esc(&job.name),
        status_badge(&lang, &job.status),
        fmt_duration(job.started_at, job.finished_at),
        running_note,
        retention_note,
        links,
        esc(&content)
    );
    web::page_project(&i18n::t(&lang, "ci.log.title"), Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

// ---------------------------------------------------------------- PR checks

/// The CI checks section rendered inside the PR merge box
/// (DESIGN.md 5.10). Returns an empty string when the repository
/// has no CI config at the PR's current head — a repository that
/// never adopted CI shows nothing at all.
pub(crate) fn pr_checks_html(
    state: &AppState,
    project: &Project,
    repo: &Repository,
    disk: &std::path::Path,
    pr: &PullRequest,
    lang: &str,
) -> String {
    let Some(head) = git_ops::branch_tip(disk, &pr.source_branch) else {
        return String::new();
    };
    if !matches!(hayatama::read_config_at(disk, &head), hayatama::ConfigRead::Ok(..) | hayatama::ConfigRead::Invalid(_)) {
        return String::new();
    }
    let base = format!("/{}/{}/pipelines", project.key, repo.name);
    let conn = state.db.lock().unwrap();
    // Expire pipelines no runner claimed in time first, so an
    // abandoned pipeline shows its no-runner reason here instead
    // of an unexplained eternal "pending".
    let _ = db::expire_unclaimed_ci_pipelines(
        &conn,
        Some(repo.id),
        db::ci_unclaimed_timeout_secs(),
    );
    // Prefer this PR's own newest pipeline for the current head;
    // fall back to any pipeline for the same commit (e.g. the push
    // pipeline when the PR event is not enabled).
    let pipeline = db::latest_ci_pipeline_for_pr(&conn, pr.id)
        .ok()
        .flatten()
        .filter(|p| p.sha == head)
        .or_else(|| db::latest_ci_pipeline_for_sha(&conn, repo.id, &head).ok().flatten());
    let Some(pipeline) = pipeline else {
        return format!(
            "<h3>{}</h3><p>{}</p>",
            i18n::t(lang, "ci.checks.title"),
            i18n::t(lang, "ci.checks.not_run")
        );
    };
    let jobs = db::list_ci_jobs(&conn, pipeline.id).unwrap_or_default();
    let mut rows = String::new();
    for j in &jobs {
        let log_link = if j.log_bytes > 0 || j.status == "running" {
            format!(
                " <a href=\"{}/{}/jobs/{}/log\">{}</a>",
                base,
                pipeline.number,
                j.id,
                i18n::t(lang, "ci.log.title")
            )
        } else {
            String::new()
        };
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&j.name),
            status_badge(lang, &j.status),
            fmt_duration(j.started_at, j.finished_at),
            log_link
        ));
    }
    let error_note = if pipeline.status == "error" && !pipeline.message.is_empty() {
        format!(
            "<div class=\"error-summary\">{}</div>",
            esc(&pipeline.message)
        )
    } else {
        String::new()
    };
    format!(
        "<h3>{}</h3><p>{} <a href=\"{}/{}\">#{}</a></p>{}\
         <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{}</table></div>",
        i18n::t(lang, "ci.checks.title"),
        status_badge(lang, &pipeline.status),
        base,
        pipeline.number,
        pipeline.number,
        error_note,
        i18n::t(lang, "ci.col.job"),
        i18n::t(lang, "ci.col.status"),
        i18n::t(lang, "ci.col.duration"),
        rows
    )
}

// ---------------------------------------------------------------- commit badge

/// A linked status badge for one commit (commit list / detail).
/// Empty when the commit has no pipeline.
pub(crate) fn commit_badge(
    lang: &str,
    project_key: &str,
    repo_name: &str,
    pipeline: Option<&CiPipeline>,
) -> String {
    match pipeline {
        Some(p) => format!(
            " <a href=\"/{}/{}/pipelines/{}\">{}</a>",
            esc(project_key),
            esc(repo_name),
            p.number,
            status_badge(lang, &p.status)
        ),
        None => String::new(),
    }
}

// ---------------------------------------------------------------- settings sections

/// The CI sections of the project settings page (variables and the
/// per-repository CI-required flag), composed like the merge-rule
/// section: small forms, no settings sprawl. Project admins only —
/// the settings page itself enforces that.
pub(crate) fn settings_sections(
    state: &AppState,
    project: &Project,
    lang: &str,
    csrf: &str,
) -> String {
    let conn = state.db.lock().unwrap();
    let variables = db::list_ci_variables(&conn, project.id).unwrap_or_default();
    let repos = db::repos_for_project(&conn, project.id).unwrap_or_default();
    let mut out = String::new();
    // Variables: values are never re-displayed (GitHub Secrets
    // style); editing means entering the value again.
    let mut rows = String::new();
    for v in &variables {
        let mut marks = String::new();
        if v.masked {
            marks.push_str(&format!(
                " <span class=\"badge\">{}</span>",
                i18n::t(lang, "ci.vars.masked")
            ));
        }
        if v.protected {
            marks.push_str(&format!(
                " <span class=\"badge\">{}</span>",
                i18n::t(lang, "ci.vars.protected")
            ));
        }
        rows.push_str(&format!(
            "<tr><td><code>{}</code>{}</td><td>{}</td>\
             <td><form method=\"post\" action=\"/{}/settings/ci_variables/delete\">{}\
             <input type=\"hidden\" name=\"key\" value=\"{}\">\
             <button type=\"submit\">{}</button></form></td></tr>",
            esc(&v.key),
            marks,
            web::fmt_ts(v.updated_at),
            esc(&project.key),
            web::csrf_field(csrf),
            esc(&v.key),
            i18n::t(lang, "common.delete")
        ));
    }
    let table = if variables.is_empty() {
        String::new()
    } else {
        format!(
            "<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th></th></tr>{}</table></div>",
            i18n::t(lang, "ci.vars.col.key"),
            i18n::t(lang, "ci.vars.col.updated"),
            rows
        )
    };
    out.push_str(&format!(
        "<h2>{}</h2><p>{}</p>{}\
         <form method=\"post\" action=\"/{}/settings/ci_variables\">{}\
         <p><label>{} <input name=\"key\" required maxlength=\"128\"></label> \
         <label>{} <input name=\"value\" type=\"password\" autocomplete=\"off\"></label><br>\
         <label><input type=\"checkbox\" name=\"masked\" checked> {}</label> \
         <label><input type=\"checkbox\" name=\"protected\"> {}</label> \
         <button type=\"submit\">{}</button></p></form>",
        i18n::t(lang, "ci.vars.title"),
        i18n::t(lang, "ci.vars.note"),
        table,
        esc(&project.key),
        web::csrf_field(csrf),
        i18n::t(lang, "ci.vars.col.key"),
        i18n::t(lang, "ci.vars.value"),
        i18n::t(lang, "ci.vars.masked"),
        i18n::t(lang, "ci.vars.protected"),
        i18n::t(lang, "common.save")
    ));
    // Per-repository CI-required flag (same pattern as merge rules).
    if !repos.is_empty() {
        let mut forms = String::new();
        for r in &repos {
            let required = db::ci_required(&conn, r.id).unwrap_or(false);
            let checked = if required { " checked" } else { "" };
            forms.push_str(&format!(
                "<form method=\"post\" action=\"/{}/settings/ci_required\">{}\
                 <p><code>{}</code> <label><input type=\"checkbox\" name=\"ci_required\"{}> {}</label> \
                 <input type=\"hidden\" name=\"repository_id\" value=\"{}\">\
                 <button type=\"submit\">{}</button></p></form>",
                esc(&project.key),
                web::csrf_field(csrf),
                esc(&r.name),
                checked,
                i18n::t(lang, "ci.required.label"),
                r.id,
                i18n::t(lang, "common.save")
            ));
        }
        out.push_str(&format!(
            "<h2>{}</h2><p>{}</p>{}",
            i18n::t(lang, "ci.required.title"),
            i18n::t(lang, "ci.required.note"),
            forms
        ));
    }
    // Per-repository human branch protection. Same form
    // pattern; unchecking both boxes is the emergency escape hatch —
    // protection never blocks changing these settings or merging a
    // pull request (merges are server-side, not pushes).
    if !repos.is_empty() {
        let mut forms = String::new();
        for r in &repos {
            let prot = db::branch_protection(&conn, r.id).unwrap_or_default();
            let direct_checked = if prot.no_direct_push { " checked" } else { "" };
            let force_checked = if prot.no_force_push { " checked" } else { "" };
            forms.push_str(&format!(
                "<form method=\"post\" action=\"/{}/settings/branch_protection\">{}\
                 <p><code>{}</code> \
                 <label><input type=\"checkbox\" name=\"no_direct_push\"{}> {}</label> \
                 <label><input type=\"checkbox\" name=\"no_force_push\"{}> {}</label> \
                 <input type=\"hidden\" name=\"repository_id\" value=\"{}\">\
                 <button type=\"submit\">{}</button></p></form>",
                esc(&project.key),
                web::csrf_field(csrf),
                esc(&r.name),
                direct_checked,
                i18n::t(lang, "branch_protection.no_direct_push"),
                force_checked,
                i18n::t(lang, "branch_protection.no_force_push"),
                r.id,
                i18n::t(lang, "common.save")
            ));
        }
        out.push_str(&format!(
            "<h2>{}</h2><p>{}</p>{}",
            i18n::t(lang, "branch_protection.title"),
            i18n::t(lang, "branch_protection.note"),
            forms
        ));
    }
    // Schedules (DESIGN.md 5.44): cron triggers registered per
    // repository. Registration itself is the opt-in; the sweep
    // rides on runner polling, and the next run is shown in the
    // effective site time zone.
    if !repos.is_empty() {
        let schedules = db::list_ci_schedules(&conn, project.id).unwrap_or_default();
        let mut rows = String::new();
        for s in &schedules {
            let repo_name = repos
                .iter()
                .find(|r| r.id == s.repo_id)
                .map(|r| r.name.clone())
                .unwrap_or_default();
            let next = if s.enabled && s.next_run_at > 0 {
                web::fmt_ts(s.next_run_at)
            } else {
                "—".to_string()
            };
            let state_label = if s.enabled {
                i18n::t(lang, "ci.schedules.enabled")
            } else {
                i18n::t(lang, "ci.schedules.disabled")
            };
            rows.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td><code>{}</code></td>\
                 <td>{}</td><td>{}</td>\
                 <td><form method=\"post\" action=\"/{}/settings/ci_schedules/toggle\" class=\"inline\">\
                 {}<input type=\"hidden\" name=\"schedule_id\" value=\"{}\">\
                 <button type=\"submit\">{}</button></form> \
                 <form method=\"post\" action=\"/{}/settings/ci_schedules/delete\" class=\"inline\">\
                 {}<input type=\"hidden\" name=\"schedule_id\" value=\"{}\">\
                 <button type=\"submit\">{}</button></form></td></tr>",
                esc(&s.name),
                esc(&repo_name),
                esc(&s.branch),
                esc(&s.cron),
                esc(&state_label),
                esc(&next),
                esc(&project.key),
                web::csrf_field(csrf),
                s.id,
                i18n::t(lang, "ci.schedules.toggle"),
                esc(&project.key),
                web::csrf_field(csrf),
                s.id,
                i18n::t(lang, "common.delete"),
            ));
        }
        let table = if schedules.is_empty() {
            format!("<p>{}</p>", i18n::t(lang, "ci.schedules.none"))
        } else {
            format!(
                "<table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{}</table>",
                i18n::t(lang, "ci.schedules.name"),
                i18n::t(lang, "ci.schedules.repo"),
                i18n::t(lang, "ci.schedules.branch"),
                i18n::t(lang, "ci.schedules.cron"),
                i18n::t(lang, "ci.schedules.state"),
                i18n::t(lang, "ci.schedules.next"),
                rows
            )
        };
        let mut repo_options = String::new();
        for r in &repos {
            repo_options.push_str(&format!(
                "<option value=\"{}\">{}</option>",
                r.id,
                esc(&r.name)
            ));
        }
        out.push_str(&format!(
            "<h2>{}</h2><p>{}</p>{}\
             <form method=\"post\" action=\"/{}/settings/ci_schedules\">{}\
             <p><label>{} <input type=\"text\" name=\"name\" maxlength=\"80\"></label> \
             <label>{} <select name=\"repository_id\">{}</select></label> \
             <label>{} <input type=\"text\" name=\"branch\" value=\"main\" size=\"12\"></label> \
             <label>{} <input type=\"text\" name=\"cron\" placeholder=\"0 3 * * *\" size=\"14\"></label> \
             <button type=\"submit\">{}</button></p></form>",
            i18n::t(lang, "ci.schedules.title"),
            i18n::t(lang, "ci.schedules.note"),
            table,
            esc(&project.key),
            web::csrf_field(csrf),
            i18n::t(lang, "ci.schedules.name"),
            i18n::t(lang, "ci.schedules.repo"),
            repo_options,
            i18n::t(lang, "ci.schedules.branch"),
            i18n::t(lang, "ci.schedules.cron"),
            i18n::t(lang, "ci.schedules.add"),
        ));
    }
    out
}

fn load_admin_project(
    state: &AppState,
    req: &Request,
) -> Result<(User, Project), Response> {
    let user = web::require_user(state, &req.headers)?;
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = web::load_project_for(state, &user, &key).ok_or_else(web::not_found)?;
    if role != "admin" {
        return Err(web::forbidden());
    }
    Ok((user, project))
}

fn valid_variable_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    key.len() <= 128
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub async fn ci_variable_upsert(state: AppState, req: Request) -> Response {
    let (user, project) = match load_admin_project(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let key = web::field(&form, "key").trim().to_string();
    let value = web::field(&form, "value");
    let masked = form.contains_key("masked");
    let protected = form.contains_key("protected");
    if !valid_variable_key(&key) || value.len() > 8 * 1024 {
        return web::redirect(&format!("/{}/settings", project.key));
    }
    {
        let conn = state.db.lock().unwrap();
        let count = db::list_ci_variables(&conn, project.id)
            .map(|v| v.len())
            .unwrap_or(0);
        let exists = db::list_ci_variables(&conn, project.id)
            .map(|vs| vs.iter().any(|v| v.key == key))
            .unwrap_or(false);
        if !exists && count >= 64 {
            return web::redirect(&format!("/{}/settings", project.key));
        }
        let _ = db::upsert_ci_variable(&conn, project.id, &key, &value, masked, protected, user.id);
    }
    // Audit at key granularity only — values never reach the log.
    eprintln!(
        "okuninushi: CI variable {} set for project {} by {}",
        key, project.key, user.login
    );
    web::redirect(&format!("/{}/settings", project.key))
}

pub async fn ci_variable_delete(state: AppState, req: Request) -> Response {
    let (_user, project) = match load_admin_project(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let key = web::field(&form, "key").trim().to_string();
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_ci_variable(&conn, project.id, &key);
    }
    web::redirect(&format!("/{}/settings", project.key))
}

pub async fn ci_required_update(state: AppState, req: Request) -> Response {
    let (user, project) = match load_admin_project(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let repo_id: i64 = web::field(&form, "repository_id").parse().unwrap_or(0);
    let required = form.contains_key("ci_required");
    {
        let conn = state.db.lock().unwrap();
        let belongs = db::repo_by_id(&conn, repo_id)
            .ok()
            .flatten()
            .map(|r| r.project_id == project.id)
            .unwrap_or(false);
        if !belongs {
            return web::forbidden();
        }
        let _ = db::set_ci_required(&conn, repo_id, required, user.id);
    }
    web::redirect(&format!("/{}/settings", project.key))
}

pub async fn branch_protection_update(state: AppState, req: Request) -> Response {
    let (user, project) = match load_admin_project(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let repo_id: i64 = web::field(&form, "repository_id").parse().unwrap_or(0);
    let protection = db::BranchProtection {
        no_direct_push: form.contains_key("no_direct_push"),
        no_force_push: form.contains_key("no_force_push"),
    };
    {
        let conn = state.db.lock().unwrap();
        let belongs = db::repo_by_id(&conn, repo_id)
            .ok()
            .flatten()
            .map(|r| r.project_id == project.id)
            .unwrap_or(false);
        if !belongs {
            return web::forbidden();
        }
        let _ = db::set_branch_protection(&conn, repo_id, protection, user.id);
    }
    web::redirect(&format!("/{}/settings", project.key))
}

/// Register a CI schedule (DESIGN.md 5.44). An unparseable cron
/// expression (or a branch/repo that does not belong) is dropped
/// silently back to the settings page, the same no-error-surface
/// style as the other settings forms.
pub async fn ci_schedule_create(state: AppState, req: Request) -> Response {
    let (user, project) = match load_admin_project(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let name = web::field(&form, "name").trim().to_string();
    let branch = web::field(&form, "branch").trim().to_string();
    let cron_text = web::field(&form, "cron").trim().to_string();
    let repo_id: i64 = web::field(&form, "repository_id").parse().unwrap_or(0);
    let cron_ok = crate::ci_cron::CronExpr::parse(&cron_text).is_ok();
    if !name.is_empty()
        && name.chars().count() <= 80
        && !branch.is_empty()
        && branch.chars().count() <= 128
        && cron_ok
    {
        let next = hayatama::schedule_next_run(&state, &cron_text, db::now_unix())
            .unwrap_or(0);
        let conn = state.db.lock().unwrap();
        let belongs = db::repo_by_id(&conn, repo_id)
            .ok()
            .flatten()
            .map(|r| r.project_id == project.id)
            .unwrap_or(false);
        let count = db::list_ci_schedules(&conn, project.id)
            .map(|v| v.len())
            .unwrap_or(0);
        if belongs && count < 32 {
            let _ = db::create_ci_schedule(
                &conn, project.id, repo_id, &name, &cron_text, &branch, next, user.id,
            );
        }
    }
    web::redirect(&format!("/{}/settings", project.key))
}

pub async fn ci_schedule_toggle(state: AppState, req: Request) -> Response {
    let (_user, project) = match load_admin_project(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let id: i64 = web::field(&form, "schedule_id").parse().unwrap_or(0);
    let sched = {
        let conn = state.db.lock().unwrap();
        db::ci_schedule_by_id(&conn, id).ok().flatten()
    };
    if let Some(s) = sched {
        if s.project_id == project.id {
            let enabled = !s.enabled;
            // Computed before locking: schedule_next_run reads
            // the site time zone through the DB lock itself.
            let next = if enabled {
                hayatama::schedule_next_run(&state, &s.cron, db::now_unix()).unwrap_or(0)
            } else {
                0
            };
            let conn = state.db.lock().unwrap();
            let _ = db::set_ci_schedule_enabled(&conn, id, enabled);
            if enabled {
                // Re-anchor the next run from now, so re-enabling
                // a long-disabled schedule does not fire a stale
                // slot immediately.
                let _ = db::mark_ci_schedule_run(&conn, id, s.last_run_at, next);
            }
        }
    }
    web::redirect(&format!("/{}/settings", project.key))
}

pub async fn ci_schedule_delete(state: AppState, req: Request) -> Response {
    let (_user, project) = match load_admin_project(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let id: i64 = web::field(&form, "schedule_id").parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    if let Ok(Some(s)) = db::ci_schedule_by_id(&conn, id) {
        if s.project_id == project.id {
            let _ = db::delete_ci_schedule(&conn, id);
        }
    }
    web::redirect(&format!("/{}/settings", project.key))
}

// ---------------------------------------------------------------- admin runners

fn require_site_admin(state: &AppState, req: &Request) -> Result<User, Response> {
    let user = web::require_user(state, &req.headers)?;
    if !user.is_admin {
        return Err(web::forbidden());
    }
    Ok(user)
}

/// A runner counts as online when it was seen within this window
/// (poll default 5s + heartbeat 60s leave generous headroom).
const RUNNER_ONLINE_SECS: i64 = 180;

fn render_runners_page(
    state: &AppState,
    user: &User,
    csrf: &str,
    new_token: Option<(&str, &str)>, // (runner name, raw token)
) -> Response {
    let lang = &user.locale;
    let (runners, projects, scopes, pending_total, recent_jobs, job_links) = {
        let conn = state.db.lock().unwrap();
        let runners = db::list_hayatamas(&conn).unwrap_or_default();
        // Sorted by key so the scope checkboxes read in a
        // stable, scannable order (DESIGN.md 5.41).
        let mut projects = db::projects_for_user(&conn, user.id, true).unwrap_or_default();
        projects.sort_by(|a, b| a.key.cmp(&b.key));
        let mut scopes = std::collections::HashMap::new();
        for r in &runners {
            scopes.insert(r.id, db::hayatama_project_scope(&conn, r.id).unwrap_or_default());
        }
        // Waiting jobs across all projects, so an
        // admin can see whether starting a runner is worthwhile.
        let (pending_total, _) = db::count_pending_ci_jobs(&conn).unwrap_or((0, Vec::new()));
        // Recent jobs per runner, with the link target of each
        // job's pipeline resolved once (DESIGN.md 5.41):
        // pipeline_id -> (project key, repository name, number).
        let mut recent_jobs: std::collections::HashMap<i64, Vec<db::CiJob>> =
            std::collections::HashMap::new();
        let mut job_links: std::collections::HashMap<i64, (String, String, i64)> =
            std::collections::HashMap::new();
        for r in &runners {
            let jobs = db::list_recent_ci_jobs_for_runner(&conn, r.id, 5)
                .unwrap_or_default();
            for j in &jobs {
                if !job_links.contains_key(&j.pipeline_id) {
                    if let Ok(Some(p)) = db::ci_pipeline_by_id(&conn, j.pipeline_id) {
                        let pkey = db::project_by_id(&conn, p.project_id)
                            .ok()
                            .flatten()
                            .map(|x| x.key)
                            .unwrap_or_default();
                        let rname = db::repo_by_id(&conn, p.repo_id)
                            .ok()
                            .flatten()
                            .map(|x| x.name)
                            .unwrap_or_default();
                        job_links.insert(p.id, (pkey, rname, p.number));
                    }
                }
            }
            recent_jobs.insert(r.id, jobs);
        }
        (runners, projects, scopes, pending_total, recent_jobs, job_links)
    };
    let now = db::now_unix();
    let mut rows = String::new();
    for r in &runners {
        let (state_label, last) = if r.last_seen_at == 0 {
            (i18n::t(lang, "ci.runners.never"), "—".to_string())
        } else if now - r.last_seen_at <= RUNNER_ONLINE_SECS {
            (i18n::t(lang, "ci.runners.online"), web::fmt_ts(r.last_seen_at))
        } else {
            (i18n::t(lang, "ci.runners.offline"), web::fmt_ts(r.last_seen_at))
        };
        // Project scope: no selection = the runner
        // may claim jobs from every project.
        let scope: &[i64] = scopes.get(&r.id).map(|v| v.as_slice()).unwrap_or(&[]);
        let scope_summary = if scope.is_empty() {
            i18n::t(lang, "ci.runners.projects.all")
        } else {
            projects
                .iter()
                .filter(|p| scope.contains(&p.id))
                .map(|p| p.key.clone())
                .collect::<Vec<_>>()
                .join(", ")
        };
        // Scope picker (DESIGN.md 5.41): a filterable grid with
        // select-all / clear-all and a live selected count,
        // wired by /assets/scope.js. Without JS it degrades to
        // the plain checkbox form it always was. The checkbox
        // markup itself is unchanged (`scope_<id>` + key label),
        // and select-all / clear-all apply to the projects the
        // filter currently shows.
        let count_text = i18n::tf(
            lang,
            "ci.runners.projects.selected",
            &[
                ("selected", &scope.len().to_string()),
                ("total", &projects.len().to_string()),
            ],
        );
        let mut boxes = String::new();
        boxes.push_str(&format!(
            "<div class=\"scope-box\" data-scope-box>\
             <div class=\"scope-tools\">\
             <input type=\"search\" class=\"scope-filter\" data-scope-filter placeholder=\"{f}\" aria-label=\"{f}\"> \
             <button type=\"button\" data-scope-all>{}</button> \
             <button type=\"button\" data-scope-none>{}</button> \
             <span class=\"scope-count\" data-scope-count data-template=\"{}\">{}</span></div>\
             <div class=\"scope-grid\">",
            i18n::t(lang, "ci.runners.projects.select_all"),
            i18n::t(lang, "ci.runners.projects.select_none"),
            esc(&i18n::t(lang, "ci.runners.projects.selected")),
            esc(&count_text),
            f = esc(&i18n::t(lang, "ci.runners.projects.filter")),
        ));
        for p in &projects {
            let checked = if scope.contains(&p.id) { " checked" } else { "" };
            boxes.push_str(&format!(
                "<label data-scope-item=\"{}\"><input type=\"checkbox\" name=\"scope_{}\"{checked}> {}</label>",
                esc(&p.key),
                p.id,
                esc(&p.key)
            ));
        }
        boxes.push_str("</div></div>");
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td>\
             <td>{}<form method=\"post\" action=\"/admin/runners/{}/projects\">{}{}\
             <button type=\"submit\">{}</button></form></td>\
             <td><form method=\"post\" action=\"/admin/runners/{}/delete\">{}\
             <button type=\"submit\">{}</button></form></td></tr>",
            esc(&r.name),
            esc(&r.description),
            esc(&state_label),
            esc(&last),
            esc(&scope_summary),
            r.id,
            web::csrf_field(csrf),
            boxes,
            i18n::t(lang, "ci.runners.projects.save"),
            r.id,
            web::csrf_field(csrf),
            i18n::t(lang, "common.delete")
        ));
        // Recent jobs this runner claimed (DESIGN.md 5.41), so
        // what a runner has been doing is visible where the
        // runner itself is managed.
        let jobs = recent_jobs.get(&r.id).cloned().unwrap_or_default();
        if !jobs.is_empty() {
            let mut jrows = String::new();
            for j in &jobs {
                let (pkey, rname, number) = job_links
                    .get(&j.pipeline_id)
                    .cloned()
                    .unwrap_or_default();
                let started = if j.started_at > 0 {
                    web::fmt_ts(j.started_at)
                } else {
                    "—".to_string()
                };
                let finished = if j.finished_at > 0 {
                    web::fmt_ts(j.finished_at)
                } else {
                    "—".to_string()
                };
                let log_link = if j.log_bytes > 0 || j.status == "running" {
                    format!(
                        " · <a href=\"/{}/{}/pipelines/{}/jobs/{}/log\">{}</a>",
                        esc(&pkey),
                        esc(&rname),
                        number,
                        j.id,
                        i18n::t(lang, "ci.log.title")
                    )
                } else {
                    String::new()
                };
                jrows.push_str(&format!(
                    "<tr><td>{}</td><td>{}</td>\
                     <td><a href=\"/{}/{}/pipelines/{}\">{} / {} #{}</a>{}</td>\
                     <td>{}</td><td>{}</td></tr>",
                    esc(&j.name),
                    status_badge(lang, &j.status),
                    esc(&pkey),
                    esc(&rname),
                    number,
                    esc(&pkey),
                    esc(&rname),
                    number,
                    log_link,
                    started,
                    finished
                ));
            }
            rows.push_str(&format!(
                "<tr class=\"runner-jobs\"><td colspan=\"6\"><strong>{}</strong>\
                 <table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></td></tr>",
                i18n::t(lang, "ci.runners.recent_jobs"),
                i18n::t(lang, "ci.col.job"),
                i18n::t(lang, "ci.col.status"),
                i18n::t(lang, "ci.title"),
                i18n::t(lang, "ci.col.started"),
                i18n::t(lang, "ci.col.finished"),
                jrows
            ));
        }
    }
    let table = if runners.is_empty() {
        format!(
            "<div class=\"blankslate\"><p>{}</p></div>",
            i18n::t(lang, "ci.runners.empty")
        )
    } else {
        format!(
            "<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{}</table></div>",
            i18n::t(lang, "ci.runners.col.name"),
            i18n::t(lang, "ci.runners.col.description"),
            i18n::t(lang, "ci.runners.col.state"),
            i18n::t(lang, "ci.runners.col.last_seen"),
            i18n::t(lang, "ci.runners.col.projects"),
            rows
        )
    };
    let notice = match new_token {
        Some((name, token)) => format!(
            "<div class=\"notice\"><p><strong>{}</strong><br><code>{}</code></p><p>{}</p></div>",
            i18n::tf(lang, "ci.runners.issued", &[("name", &esc(name))]),
            esc(token),
            i18n::t(lang, "ci.runners.issued_note")
        ),
        None => String::new(),
    };
    let crumbs = web::root_crumbs(
        lang,
        vec![(
            i18n::t(lang, "ci.runners.title"),
            "/admin/runners".to_string(),
        )],
    );
    let body = format!(
        "{crumbs}<h1>{}</h1><p>{}</p><p>{}</p><p>{}</p>{notice}{table}\
         <h2>{}</h2><form method=\"post\" action=\"/admin/runners\">{}\
         <p><label>{} <input name=\"name\" required maxlength=\"64\"></label> \
         <label>{} <input name=\"description\" maxlength=\"200\"></label> \
         <button type=\"submit\">{}</button></p></form>\
         <script src=\"/assets/scope.js\" defer></script>",
        i18n::t(lang, "ci.runners.title"),
        i18n::t(lang, "ci.runners.note"),
        i18n::t(lang, "ci.runners.projects.note"),
        i18n::tf(
            lang,
            "ci.runners.pending_jobs",
            &[("count", &pending_total.to_string())],
        ),
        i18n::t(lang, "ci.runners.add"),
        web::csrf_field(csrf),
        i18n::t(lang, "ci.runners.col.name"),
        i18n::t(lang, "ci.runners.col.description"),
        i18n::t(lang, "common.create"),
        crumbs = crumbs,
        notice = notice,
        table = table
    );
    web::page(&i18n::t(lang, "ci.runners.title"), Some(user), csrf, &body)
}

pub async fn admin_runners_page(state: AppState, req: Request) -> Response {
    let user = match require_site_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    render_runners_page(&state, &user, &csrf, None)
}

pub async fn admin_runner_create(state: AppState, req: Request) -> Response {
    let user = match require_site_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let name = web::field(&form, "name").trim().to_string();
    let description = web::field(&form, "description").trim().to_string();
    let csrf = futsunushi::csrf_token(&req.headers);
    if name.is_empty() || name.chars().count() > 64 {
        return render_runners_page(&state, &user, &csrf, None);
    }
    let raw = format!("okuninushi-ci_{}", futsunushi::random_token());
    {
        let conn = state.db.lock().unwrap();
        let _ = db::create_hayatama(&conn, &name, &description, &futsunushi::sha256_hex(&raw), user.id);
    }
    render_runners_page(&state, &user, &csrf, Some((&name, &raw)))
}

/// Save a runner's project scope. One checkbox per
/// project (`scope_<project_id>`); no box checked clears the
/// restriction, so the runner may claim jobs from all projects.
pub async fn admin_runner_projects(state: AppState, req: Request) -> Response {
    let user = match require_site_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let id: i64 = req.param("id").unwrap_or("").parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        let projects = db::projects_for_user(&conn, user.id, true).unwrap_or_default();
        let selected: Vec<i64> = projects
            .iter()
            .filter(|p| form.contains_key(&format!("scope_{}", p.id)))
            .map(|p| p.id)
            .collect();
        let _ = db::set_hayatama_project_scope(&conn, id, &selected);
    }
    web::redirect("/admin/runners")
}

pub async fn admin_runner_delete(state: AppState, req: Request) -> Response {
    let _user = match require_site_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let id: i64 = req.param("id").unwrap_or("").parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_hayatama(&conn, id);
    }
    web::redirect("/admin/runners")
}
