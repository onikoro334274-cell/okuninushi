//! Pull request UI (DESIGN.md section 5.6).
//!
//! Branch list, PR list/create/detail, a parsed unified-diff view
//! with file- and line-level comments, reviews (approve / request
//! changes) and merging done entirely with git plumbing
//! (`merge-tree --write-tree` + `commit-tree` + a compare-and-swap
//! `update-ref`), so no working copy is ever needed. AI accounts
//! (users.is_ai) may merge by default; a project admin can disable
//! AI merging per project (`projects.ai_merge_allowed`, DESIGN.md
//! 5.7), in which case AI users are refused server-side.

use kunitokotachi::{Request, Response};
use std::collections::{HashMap, HashSet};

use crate::futsunushi;
use crate::db::{self, PrComment, Project, PullRequest, Repository, User};
use crate::git_http;
use crate::git_ops::{self, MergeTree};
use crate::i18n;
use crate::markdown;
use crate::web::{self, csrf_field, error_summary, esc, field, field_error, fmt_ts, url_encode, FormError};
use crate::AppState;

// ---------- shared helpers ----------

fn user_label(conn: &db::Connection, id: Option<i64>) -> String {
    match id {
        None => "－".to_string(),
        Some(uid) => match db::user_by_id(conn, uid).ok().flatten() {
            Some(u) => web::user_label_text(&u.display_name, &u.login),
            None => "－".to_string(),
        },
    }
}

/// HTML form of `user_label`: the label escaped, plus the AI badge
/// when the account is an AI worker. For HTML contexts
/// only — plain-text contexts keep `user_label`.
fn user_label_html(conn: &db::Connection, id: Option<i64>) -> String {
    let mut s = esc(&user_label(conn, id));
    if let Some(uid) = id {
        let is_ai = db::user_by_id(conn, uid)
            .ok()
            .flatten()
            .map(|u| u.is_ai)
            .unwrap_or(false);
        if is_ai {
            s.push(' ');
            s.push_str(web::AI_BADGE);
        }
    }
    s
}

fn can_write(role: &str) -> bool {
    role == "admin" || role == "developer"
}

fn err_page(user: &User, csrf: &str, status: u16, msg: &str) -> Response {
    let lang = &user.locale;
    let body = format!(
        "<h1>{}</h1><p class=\"err\" role=\"alert\">{}</p>",
        i18n::t(lang, "common.error"),
        esc(msg)
    );
    let title = i18n::t(lang, "common.error");
    let mut resp = web::page(&title, Some(user), csrf, &body);
    resp.status = status;
    resp
}

/// Link context for rendering this project's PR bodies and comments.
fn link_ctx(conn: &db::Connection, project: &Project) -> markdown::LinkCtx {
    let wiki_titles = db::list_wiki_pages(conn, project.id)
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.title)
        .collect();
    let issue_numbers = db::all_issues(conn, project.id)
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.number)
        .collect();
    markdown::LinkCtx {
        project_key: project.key.clone(),
        wiki_titles,
        issue_numbers,
        page_title: None,
        attachments: HashMap::new(),
    }
}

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
    let (project, role) = web::load_project_for(state, &user, &key).ok_or_else(web::not_found)?;
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let repo = {
        let conn = state.db.lock().unwrap();
        db::repo_by_name(&conn, project.id, &repo_name)
            .ok()
            .flatten()
            .ok_or_else(web::not_found)?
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

fn load_pr(state: &AppState, ctx: &Ctx, req: &Request) -> Result<PullRequest, Response> {
    let number: i64 = req
        .param("number")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    db::pr_by_number(&conn, ctx.repo.id, number)
        .ok()
        .flatten()
        .ok_or_else(web::not_found)
}

fn header(ctx: &Ctx) -> String {
    let lang = &ctx.user.locale;
    format!(
        "<h1><a href=\"/{}\">{}</a> / <a href=\"/{}/{}\">{}</a></h1>\
         <p><a href=\"/{}/{}\">{}</a> · <a href=\"/{}/{}/commits\">{}</a> · \
         <a href=\"/{}/{}/branches\">{}</a> · <a href=\"/{}/{}/pulls\">{}</a> · \
         <a href=\"/{}/{}/search\">{}</a></p>",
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
        i18n::t(lang, "repo.search")
    )
}

/// Breadcrumbs inside this repository
/// （プロジェクト / {project} / {repo} / tail…).
fn repo_crumbs(ctx: &Ctx, tail: Vec<(String, String)>) -> String {
    let lang = &ctx.user.locale;
    let mut items = vec![(
        ctx.repo.name.clone(),
        format!("/{}/{}", ctx.project.key, ctx.repo.name),
    )];
    items.extend(tail);
    crate::web::project_crumbs(lang, &ctx.project, items)
}

fn pr_url(ctx: &Ctx, number: i64) -> String {
    format!("/{}/{}/pulls/{}", ctx.project.key, ctx.repo.name, number)
}

fn status_label(lang: &str, status: &str) -> String {
    i18n::t(lang, &format!("pulls.status.{status}"))
}

// ---------- branch list ----------

pub async fn branches_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let branches = git_ops::list_branches(&ctx.disk);
    let mut rows = String::new();
    for b in &branches {
        let latest = git_ops::list_commits(&ctx.disk, b, 1)
            .ok()
            .and_then(|mut v| v.pop());
        let (subj, date) = match &latest {
            Some(c) => (esc(&c.subject), fmt_ts(c.timestamp)),
            None => (String::new(), String::new()),
        };
        let default_badge = if *b == ctx.repo.default_branch {
            format!(" <span>({})</span>", i18n::t(lang, "branches.default"))
        } else {
            String::new()
        };
        rows.push_str(&format!(
            "<tr><td><a href=\"/{}/{}/tree?ref={}\">{}</a>{}</td><td>{}</td><td>{}</td>\
             <td><a href=\"/{}/{}/pulls/new?source={}\">{}</a></td></tr>",
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            url_encode(b, false),
            esc(b),
            default_badge,
            subj,
            date,
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            url_encode(b, false),
            i18n::t(lang, "branches.new_pr")
        ));
    }
    if rows.is_empty() {
        rows = format!(
            "<tr><td colspan=\"4\" class=\"empty-cell\">{}</td></tr>",
            i18n::t(lang, "branches.empty")
        );
    }
    let crumbs = repo_crumbs(
        &ctx,
        vec![(
            i18n::t(lang, "repo.branches"),
            format!("/{}/{}/branches", ctx.project.key, ctx.repo.name),
        )],
    );
    let ptabs = crate::web::project_tabs(&state, lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}{}<h2>{}</h2><div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{}</table></div>",
        crumbs,
        ptabs,
        header(&ctx),
        i18n::t(lang, "branches.heading"),
        i18n::t(lang, "branches.col.branch"),
        i18n::t(lang, "branches.col.latest"),
        i18n::t(lang, "branches.col.date"),
        rows
    );
    let title = i18n::t(lang, "branches.title");
    web::page(&title, Some(&ctx.user), &ctx.csrf, &body)
}

// ---------- tag list ----------

pub async fn tags_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let tags = git_ops::list_tags(&ctx.disk);
    let mut rows = String::new();
    for t in &tags {
        let latest = git_ops::list_commits(&ctx.disk, t, 1)
            .ok()
            .and_then(|mut v| v.pop());
        let (subj, date) = match &latest {
            Some(c) => (esc(&c.subject), fmt_ts(c.timestamp)),
            None => (String::new(), String::new()),
        };
        rows.push_str(&format!(
            "<tr><td><a href=\"/{}/{}/tree?ref={}\">{}</a></td><td>{}</td><td>{}</td></tr>",
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            url_encode(t, false),
            esc(t),
            subj,
            date
        ));
    }
    if rows.is_empty() {
        rows = format!(
            "<tr><td colspan=\"3\" class=\"empty-cell\">{}</td></tr>",
            i18n::t(lang, "tags.empty")
        );
    }
    let crumbs = repo_crumbs(
        &ctx,
        vec![(
            i18n::t(lang, "repo.tags"),
            format!("/{}/{}/tags", ctx.project.key, ctx.repo.name),
        )],
    );
    let ptabs = crate::web::project_tabs(&state, lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}{}<h2>{}</h2><div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
        crumbs,
        ptabs,
        header(&ctx),
        i18n::t(lang, "tags.heading"),
        i18n::t(lang, "tags.col.tag"),
        i18n::t(lang, "branches.col.latest"),
        i18n::t(lang, "branches.col.date"),
        rows
    );
    let title = i18n::t(lang, "tags.title");
    web::page(&title, Some(&ctx.user), &ctx.csrf, &body)
}

// ---------- PR list ----------

pub async fn pulls_list_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let status_filter = req
        .query_get("status")
        .filter(|s| ["open", "merged", "closed", "all"].contains(s))
        .unwrap_or("open")
        .to_string();
    let (prs, conn) = {
        let conn = state.db.lock().unwrap();
        let prs = db::list_pull_requests(&conn, ctx.repo.id, Some(&status_filter))
            .unwrap_or_default();
        (prs, conn)
    };
    let draft_ids = db::pr_draft_ids(&conn, ctx.repo.id).unwrap_or_default();
    let mut rows = String::new();
    for pr in &prs {
        let count = db::pr_comment_count(&conn, pr.id).unwrap_or(0);
        let draft_badge = if draft_ids.contains(&pr.id) {
            format!(
                " <span class=\"badge draft\">{}</span>",
                i18n::t(lang, "pulls.draft.badge")
            )
        } else {
            String::new()
        };
        rows.push_str(&format!(
            "<tr><td><a href=\"{}\">#{}</a></td>\
             <td><a href=\"{}\">{}</a>{}</td>\
             <td><code>{}</code> → <code>{}</code></td>\
             <td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            pr_url(&ctx, pr.number),
            pr.number,
            pr_url(&ctx, pr.number),
            esc(&pr.title),
            draft_badge,
            esc(&pr.source_branch),
            esc(&pr.target_branch),
            user_label_html(&conn, Some(pr.author_id)),
            esc(&status_label(lang, &pr.status)),
            fmt_ts(pr.created_at),
            count
        ));
    }
    drop(conn);
    if rows.is_empty() {
        rows = format!(
            "<tr><td colspan=\"7\" class=\"empty-cell\">{}</td></tr>",
            i18n::t(lang, "pulls.empty")
        );
    }
    let mut tabs = String::new();
    for s in ["open", "merged", "closed", "all"] {
        let label = if s == "all" {
            i18n::t(lang, "pulls.filter.all")
        } else {
            status_label(lang, s)
        };
        if s == status_filter {
            tabs.push_str(&format!(
                "<a href=\"/{}/{}/pulls?status={}\" class=\"active\" aria-current=\"page\">{}</a>",
                esc(&ctx.project.key),
                esc(&ctx.repo.name),
                s,
                esc(&label)
            ));
        } else {
            tabs.push_str(&format!(
                "<a href=\"/{}/{}/pulls?status={}\">{}</a>",
                esc(&ctx.project.key),
                esc(&ctx.repo.name),
                s,
                esc(&label)
            ));
        }
    }
    let new_link = if can_write(&ctx.role) {
        format!(
            "<p><a href=\"/{}/{}/pulls/new\">{}</a></p>",
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            i18n::t(lang, "pulls.new")
        )
    } else {
        String::new()
    };
    let crumbs = repo_crumbs(
        &ctx,
        vec![(
            i18n::t(lang, "pulls.title"),
            format!("/{}/{}/pulls", ctx.project.key, ctx.repo.name),
        )],
    );
    let ptabs = crate::web::project_tabs(&state, lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}{}<h2>{}</h2>{}<nav class=\"tabs\">{}</nav>\
         <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
        crumbs,
        ptabs,
        header(&ctx),
        i18n::t(lang, "pulls.heading"),
        new_link,
        tabs,
        i18n::t(lang, "pulls.col.number"),
        i18n::t(lang, "pulls.col.title"),
        i18n::t(lang, "pulls.col.branches"),
        i18n::t(lang, "pulls.col.author"),
        i18n::t(lang, "common.status"),
        i18n::t(lang, "pulls.col.created"),
        i18n::t(lang, "pulls.col.comments"),
        rows
    );
    let title = i18n::t(lang, "pulls.title");
    web::page(&title, Some(&ctx.user), &ctx.csrf, &body)
}

// ---------- PR creation ----------

fn branch_options(branches: &[String], selected: &str) -> String {
    let mut out = String::new();
    for b in branches {
        let sel = if b == selected { " selected" } else { "" };
        out.push_str(&format!("<option value=\"{}\"{}>{}</option>", esc(b), sel, esc(b)));
    }
    out
}

/// The values the PR create form renders with; on a validation
/// failure they are the submitted ones.
struct PullFormValues {
    source_branch: String,
    target_branch: String,
    title: String,
    body: String,
    draft: bool,
}

impl PullFormValues {
    fn from_form(form: &HashMap<String, String>) -> Self {
        PullFormValues {
            source_branch: field(form, "source_branch"),
            target_branch: field(form, "target_branch"),
            title: field(form, "title"),
            body: field(form, "body"),
            draft: form.contains_key("draft"),
        }
    }
}

pub async fn pulls_new_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let branches = git_ops::list_branches(&ctx.disk);
    let source_default = req
        .query_get("source")
        .filter(|s| branches.contains(&s.to_string()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            branches
                .iter()
                .find(|b| **b != ctx.repo.default_branch)
                .cloned()
                .unwrap_or_else(|| branches.first().cloned().unwrap_or_default())
        });
    let target_default = req
        .query_get("target")
        .filter(|s| branches.contains(&s.to_string()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| ctx.repo.default_branch.clone());
    // A fresh form starts from the project's PR template, when one
    // is registered; validation re-renders keep the
    // submitted text instead (see pulls_create_submit).
    let template_body = {
        let conn = state.db.lock().unwrap();
        db::pr_template_body(&conn, ctx.project.id)
            .ok()
            .flatten()
            .unwrap_or_default()
    };
    let values = PullFormValues {
        source_branch: source_default,
        target_branch: target_default,
        title: String::new(),
        body: template_body,
        draft: false,
    };
    let ptabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
    render_pulls_new(&ctx, &ptabs, &values, &[], 200)
}

/// The PR create page, shared by the fresh page and the
/// validation failure re-render.
fn render_pulls_new(
    ctx: &Ctx,
    ptabs: &str,
    values: &PullFormValues,
    errors: &[FormError],
    status: u16,
) -> Response {
    let lang = &ctx.user.locale;
    let branches = git_ops::list_branches(&ctx.disk);
    let crumbs = repo_crumbs(
        ctx,
        vec![
            (
                i18n::t(lang, "pulls.title"),
                format!("/{}/{}/pulls", ctx.project.key, ctx.repo.name),
            ),
            (
                i18n::t(lang, "pulls.new.title"),
                format!("/{}/{}/pulls/new", ctx.project.key, ctx.repo.name),
            ),
        ],
    );
    if branches.len() < 2 {
        let body = format!(
            "{}{}{}<h2>{}</h2><p>{}</p>",
            crumbs,
            ptabs,
            header(ctx),
            i18n::t(lang, "pulls.new.title"),
            i18n::t(lang, "pulls.need_two_branches")
        );
        let title = i18n::t(lang, "pulls.new.title");
        return web::page(&title, Some(&ctx.user), &ctx.csrf, &body);
    }
    let body = format!(
        "{}{}{}<h2>{}</h2>{}\
         <form method=\"post\" action=\"/{}/{}/pulls\" class=\"vform\">{}\
         <p><label>{} <select id=\"field-source_branch\" name=\"source_branch\">{}</select></label>{} → \
         <label>{} <select id=\"field-target_branch\" name=\"target_branch\">{}</select></label>{}</p>\
         <p><label>{}<br><input id=\"field-title\" name=\"title\" size=\"60\" required value=\"{}\"></label>{}</p>\
         <p><label>{}<br><textarea name=\"body\" rows=\"6\" cols=\"70\">{}</textarea></label></p>\
         <p><label><input type=\"checkbox\" name=\"draft\"{}> {}</label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        crumbs,
        ptabs,
        header(ctx),
        i18n::t(lang, "pulls.new.title"),
        error_summary(lang, errors),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        csrf_field(&ctx.csrf),
        i18n::t(lang, "pulls.new.source"),
        branch_options(&branches, &values.source_branch),
        field_error(errors, "source_branch"),
        i18n::t(lang, "pulls.new.target"),
        branch_options(&branches, &values.target_branch),
        field_error(errors, "target_branch"),
        i18n::t(lang, "pulls.new.pr_title"),
        esc(&values.title),
        field_error(errors, "title"),
        i18n::t(lang, "pulls.new.body"),
        esc(&values.body),
        if values.draft { " checked" } else { "" },
        i18n::t(lang, "pulls.draft.create_label"),
        i18n::t(lang, "pulls.create")
    );
    let title = i18n::t(lang, "pulls.new.title");
    let mut resp = web::page(&title, Some(&ctx.user), &ctx.csrf, &body);
    resp.status = status;
    resp
}

pub async fn pulls_create_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let lang = ctx.user.locale.clone();
    let err = |msg: &str| err_page(&ctx.user, &ctx.csrf, 400, msg);
    let source = field(&form, "source_branch");
    let target = field(&form, "target_branch");
    let title = field(&form, "title").trim().to_string();
    let body_text = field(&form, "body");
    // Collect every validation error so the create form can be
    // re-rendered with all of them listed and the input kept.
    let mut errors: Vec<FormError> = Vec::new();
    if title.is_empty() {
        errors.push(FormError::field(
            "title",
            i18n::t(&lang, "pulls.error.title_required"),
        ));
    }
    if source == target {
        errors.push(FormError::field(
            "source_branch",
            i18n::t(&lang, "pulls.error.same_branch"),
        ));
    }
    let branches = git_ops::list_branches(&ctx.disk);
    let source_ok = branches.contains(&source);
    let target_ok = branches.contains(&target);
    if !source_ok {
        errors.push(FormError::field(
            "source_branch",
            i18n::t(&lang, "pulls.error.branch_missing"),
        ));
    }
    if !target_ok {
        errors.push(FormError::field(
            "target_branch",
            i18n::t(&lang, "pulls.error.branch_missing"),
        ));
    }
    if source_ok && target_ok && source != target {
        // There must be at least one commit in source that target lacks.
        let has_changes = match (
            git_ops::branch_tip(&ctx.disk, &source),
            git_ops::branch_tip(&ctx.disk, &target),
        ) {
            (Some(s), Some(t)) => {
                git_ops::merge_base(&ctx.disk, &t, &s).map(|mb| mb != s).unwrap_or(false)
            }
            _ => false,
        };
        if !has_changes {
            errors.push(FormError::global(i18n::t(&lang, "pulls.error.no_changes")));
        }
    }
    let conn = state.db.lock().unwrap();
    if errors.is_empty()
        && db::open_pr_exists(&conn, ctx.repo.id, &source, &target).unwrap_or(false)
    {
        errors.push(FormError::global(i18n::t(&lang, "pulls.error.duplicate")));
    }
    if !errors.is_empty() {
        drop(conn);
        let values = PullFormValues::from_form(&form);
        let ptabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
        return render_pulls_new(&ctx, &ptabs, &values, &errors, 400);
    }
    let pr_id = match db::create_pull_request(
        &conn,
        ctx.repo.id,
        &source,
        &target,
        &title,
        &body_text,
        ctx.user.id,
    ) {
        Ok(id) => id,
        Err(_) => return err(&i18n::t(&lang, "pulls.error.create_failed")),
    };
    if form.contains_key("draft") {
        let _ = db::set_pr_draft(&conn, pr_id, true);
    }
    // Mutual issue links from `Refs #n` (or `Closes #n`) in the body.
    for (number, _closes) in git_http::scan_issue_refs(&body_text) {
        if let Ok(Some(issue)) = db::issue_by_number(&conn, ctx.project.id, number) {
            let _ = db::link_pr_issue(&conn, pr_id, issue.id);
        }
    }
    let pr = db::pr_by_id(&conn, pr_id).ok().flatten();
    match pr {
        Some(pr) => {
            crate::sarutahiko::emit(crate::sarutahiko::Event::pull(
                "pull.created",
                ctx.project.id,
                ctx.user.id,
                pr.id,
            ));
            crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::pull(
                "pull_request.created",
                ctx.project.id,
                ctx.user.id,
                pr.id,
            ));
            // CI trigger: a new PR runs its pipeline for
            // the source tip when the config opts in.
            drop(conn);
            crate::hayatama::on_pr_changed(&state, &pr, ctx.user.id);
            web::redirect(&pr_url(&ctx, pr.number))
        }
        None => err(&i18n::t(&lang, "pulls.error.create_failed")),
    }
}

// ---------- diff parsing / rendering ----------

#[derive(Debug, Clone)]
struct DiffLine {
    kind: u8, // b' ', b'+', b'-', b'\\'
    text: String,
    old_no: Option<i64>,
    new_no: Option<i64>,
}

#[derive(Debug, Clone)]
struct DiffFile {
    path: String,
    lines: Vec<DiffLine>,
}

fn parse_diff(text: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut old_path = String::new();
    let (mut old_no, mut new_no) = (0i64, 0i64);
    for line in text.lines() {
        if line.starts_with("diff --git ") {
            files.push(DiffFile {
                path: String::new(),
                lines: Vec::new(),
            });
            old_path.clear();
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("--- ") {
            old_path = rest
                .strip_prefix("a/")
                .unwrap_or(rest)
                .trim()
                .to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            let p = rest.strip_prefix("b/").unwrap_or(rest).trim();
            file.path = if p == "/dev/null" {
                old_path.clone()
            } else {
                p.to_string()
            };
            continue;
        }
        if line.starts_with("@@ ") {
            // @@ -<old>[,<n>] +<new>[,<n>] @@
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                old_no = parts[1]
                    .trim_start_matches('-')
                    .split(',')
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                new_no = parts[2]
                    .trim_start_matches('+')
                    .split(',')
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            }
            continue;
        }
        if file.path.is_empty() {
            // Header lines before +++ (index, modes, ...) — not content.
            continue;
        }
        let mut chars = line.chars();
        let kind = chars.next().unwrap_or(' ');
        let content: String = chars.collect();
        match kind {
            '+' => {
                file.lines.push(DiffLine {
                    kind: b'+',
                    text: content,
                    old_no: None,
                    new_no: Some(new_no),
                });
                new_no += 1;
            }
            '-' => {
                file.lines.push(DiffLine {
                    kind: b'-',
                    text: content,
                    old_no: Some(old_no),
                    new_no: None,
                });
                old_no += 1;
            }
            '\\' => {
                file.lines.push(DiffLine {
                    kind: b'\\',
                    text: line.to_string(),
                    old_no: None,
                    new_no: None,
                });
            }
            _ => {
                file.lines.push(DiffLine {
                    kind: b' ',
                    text: content,
                    old_no: Some(old_no),
                    new_no: Some(new_no),
                });
                old_no += 1;
                new_no += 1;
            }
        }
    }
    files.retain(|f| !f.path.is_empty());
    files
}

fn comment_block(
    conn: &db::Connection,
    lctx: &markdown::LinkCtx,
    comments: &[&PrComment],
) -> String {
    let mut out = String::new();
    for c in comments {
        out.push_str(&format!(
            "<div class=\"pr-lc-item\"><p><strong>{}</strong> · {}</p>{}</div>",
            user_label_html(conn, Some(c.user_id)),
            fmt_ts(c.created_at),
            if c.body.trim().is_empty() {
                String::new()
            } else {
                markdown::render_markdown_linked(&c.body, lctx)
            }
        ));
    }
    out
}

// Diff/PR styles (table.diff, .pr-*) live in the shared external
// stylesheet (/assets/app.css, assets.rs) — no <style> block here.

/// Files with more changed lines than this start folded in the PR
/// diff using staged display for large changes.
const DIFF_FOLD_LINES: usize = 300;

// ---------- PR detail ----------

pub async fn pull_detail_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let pr = match load_pr(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    let comments = db::list_pr_comments(&conn, pr.id).unwrap_or_default();
    let linked_issues = db::issues_for_pr(&conn, pr.id).unwrap_or_default();
    let reviewer_ids = db::list_pr_reviewers(&conn, pr.id).unwrap_or_default();
    let members = db::members_with_ids(&conn, ctx.project.id).unwrap_or_default();
    let lctx = link_ctx(&conn, &ctx.project);
    // Pull request state: draft flag, the shared mergeability decision,
    // an armed auto-merge, this user's review mark and saved replies.
    let is_draft = db::pr_is_draft(&conn, pr.id).unwrap_or(false);
    let merge_state = db::merge_check(&conn, &pr, &ctx.project, &ctx.user, &ctx.disk).unwrap_or(
        db::MergeCheck { required_approvals: 0, approvals: 0, blockers: Vec::new() },
    );
    let arm = db::auto_merge_arm(&conn, pr.id).unwrap_or(None);
    let arm_user_label = arm
        .as_ref()
        .map(|a| user_label_html(&conn, Some(a.requested_by)));
    let my_mark = db::review_mark(&conn, pr.id, ctx.user.id).unwrap_or(None);
    let my_replies = db::list_saved_replies(&conn, ctx.user.id).unwrap_or_default();
    let reply_prefill: Option<String> = req
        .query_get("reply")
        .and_then(|v| v.parse::<i64>().ok())
        .and_then(|id| my_replies.iter().find(|r| r.id == id))
        .map(|r| r.body.clone());

    // --- header / meta ---
    let mut meta = format!(
        "<p><span class=\"pr-badge\">{}</span> <code>{}</code> → <code>{}</code> · {} · {}</p>",
        esc(&status_label(&lang, &pr.status)),
        esc(&pr.source_branch),
        esc(&pr.target_branch),
        user_label_html(&conn, Some(pr.author_id)),
        fmt_ts(pr.created_at)
    );
    if pr.status == "merged" {
        let method_label = match pr.merge_method.as_deref() {
            Some("squash") => i18n::t(&lang, "pulls.method.squash"),
            _ => i18n::t(&lang, "pulls.method.merge"),
        };
        meta.push_str(&format!(
            "<p>{}</p>",
            i18n::tf(
                &lang,
                "pulls.merged_by",
                &[
                    ("user", &user_label_html(&conn, pr.merged_by)),
                    ("date", &pr.merged_at.map(fmt_ts).unwrap_or_default()),
                    ("method", &esc(&method_label)),
                ],
            )
        ));
    }
    if is_draft {
        meta.push_str(&format!(
            "<p><span class=\"badge draft\">{}</span> {}</p>",
            i18n::t(&lang, "pulls.draft.badge"),
            i18n::t(&lang, "pulls.draft.note")
        ));
    }
    // --- reviewers ---
    let mut reviewers_html = format!(
        "<h2>{}</h2>",
        i18n::t(&lang, "pulls.reviewers")
    );
    if reviewer_ids.is_empty() {
        reviewers_html.push_str(&format!(
            "<p>{}</p>",
            i18n::t(&lang, "pulls.reviewers.none")
        ));
    } else {
        reviewers_html.push_str("<ul>");
        for uid in &reviewer_ids {
            reviewers_html.push_str(&format!(
                "<li>{}",
                user_label_html(&conn, Some(*uid))
            ));
            if can_write(&ctx.role) && pr.status == "open" {
                reviewers_html.push_str(&format!(
                    " <form method=\"post\" action=\"{}/reviewers/delete\" class=\"inline-form\">{}\
                     <input type=\"hidden\" name=\"user_id\" value=\"{}\">\
                     <button type=\"submit\">{}</button></form>",
                    pr_url(&ctx, pr.number),
                    csrf_field(&ctx.csrf),
                    uid,
                    i18n::t(&lang, "pulls.reviewers.remove")
                ));
            }
            reviewers_html.push_str("</li>");
        }
        reviewers_html.push_str("</ul>");
    }
    if can_write(&ctx.role) && pr.status == "open" {
        let candidates: Vec<&(i64, String, String, String)> = members
            .iter()
            .filter(|(uid, _, _, _)| !reviewer_ids.contains(uid))
            .collect();
        if !candidates.is_empty() {
            let mut opts = String::new();
            for (uid, login, display, _role) in &candidates {
                opts.push_str(&format!(
                    "<option value=\"{}\">{}</option>",
                    uid,
                    esc(&web::user_label_text(display, login))
                ));
            }
            reviewers_html.push_str(&format!(
                "<form method=\"post\" action=\"{}/reviewers\">{}\
                 <p><label>{} <select name=\"user_id\">{}</select></label> \
                 <button type=\"submit\">{}</button></p></form>",
                pr_url(&ctx, pr.number),
                csrf_field(&ctx.csrf),
                i18n::t(&lang, "pulls.reviewers.add_label"),
                opts,
                i18n::t(&lang, "common.add")
            ));
        }
    }

    let body_html = if pr.body.trim().is_empty() {
        String::new()
    } else {
        markdown::render_markdown_linked(&pr.body, &lctx)
    };
    let mut linked_html = String::new();
    if !linked_issues.is_empty() {
        linked_html.push_str(&format!(
            "<h2>{}</h2><ul>",
            i18n::t(&lang, "pulls.detail.linked_issues")
        ));
        for i in &linked_issues {
            linked_html.push_str(&format!(
                "<li><a href=\"/{}/issues/{}\">#{} {}</a></li>",
                esc(&ctx.project.key),
                i.number,
                i.number,
                esc(&i.subject)
            ));
        }
        linked_html.push_str("</ul>");
    }

    // --- diff with line/file comments ---
    let line_comments: Vec<&PrComment> = comments.iter().filter(|c| c.path.is_some()).collect();
    let mut by_anchor: HashMap<(String, Option<i64>), Vec<&PrComment>> = HashMap::new();
    for c in &line_comments {
        if let Some(p) = &c.path {
            by_anchor.entry((p.clone(), c.line)).or_default().push(c);
        }
    }
    let source_tip = git_ops::branch_tip(&ctx.disk, &pr.source_branch);
    let target_tip = git_ops::branch_tip(&ctx.disk, &pr.target_branch);
    // "Changes since your last review": when this user
    // has a recorded review head and the branch moved since, the
    // page can diff from the reviewed commit instead of the target.
    // Approvals are never kept alive by patch-id comparison.
    let mark_moved = match (&my_mark, &source_tip) {
        (Some(m), Some(t)) => m != t,
        _ => false,
    };
    let since_mode = mark_moved && req.query_get("since_review").is_some();
    // "Changed lines only": the diff is re-requested
    // with zero context and the renderer suppresses the rest, so a
    // long diff collapses to just its edits. Line comments whose
    // anchor line is not rendered are kept visible in a per-file
    // leftover block instead of silently disappearing.
    let changes_only = req.query_get("diff").map(|v| v == "changes").unwrap_or(false);
    let diff_text = if since_mode {
        match (&my_mark, &source_tip) {
            (Some(m), Some(t)) => {
                if changes_only {
                    git_ops::diff_range_ctx(&ctx.disk, m, t, 0).unwrap_or_default()
                } else {
                    git_ops::diff_range(&ctx.disk, m, t).unwrap_or_default()
                }
            }
            _ => String::new(),
        }
    } else {
        match (&target_tip, &source_tip) {
            (Some(t), Some(s)) => {
                if changes_only {
                    git_ops::diff_between_ctx(&ctx.disk, t, s, 0).unwrap_or_default()
                } else {
                    git_ops::diff_between(&ctx.disk, t, s).unwrap_or_default()
                }
            }
            _ => String::new(),
        }
    };
    let files = parse_diff(&diff_text);
    // Diff totals are always stated up front (never silently
    // truncated), and files past the fold threshold start closed.
    let total_add: usize = files
        .iter()
        .map(|f| f.lines.iter().filter(|l| l.kind == b'+').count())
        .sum();
    let total_del: usize = files
        .iter()
        .map(|f| f.lines.iter().filter(|l| l.kind == b'-').count())
        .sum();
    let file_changed = |f: &DiffFile| {
        f.lines.iter().filter(|l| l.kind == b'+' || l.kind == b'-').count()
    };
    let any_folded = files.iter().any(|f| file_changed(f) > DIFF_FOLD_LINES);
    let mut rendered_paths: HashSet<String> = HashSet::new();
    // Comment form target (from ?cpath=&cline= links in the diff).
    let target_path = req.query_get("cpath").map(|s| s.to_string());
    let target_line: Option<i64> = req.query_get("cline").and_then(|v| v.parse().ok());
    let mut comment_form = String::new();
    if let (Some(path), true) = (&target_path, can_write(&ctx.role) && pr.status == "open") {
        let target_label = match target_line {
            Some(n) => i18n::tf(
                &lang,
                "pulls.comment.line_target",
                &[("path", &esc(path)), ("line", &n.to_string())],
            ),
            None => i18n::tf(
                &lang,
                "pulls.comment.file_target",
                &[("path", &esc(path))],
            ),
        };
        let line_input = match target_line {
            Some(n) => format!("<input type=\"hidden\" name=\"line\" value=\"{}\">", n),
            None => String::new(),
        };
        comment_form = format!(
            "<form method=\"post\" action=\"{}/line_comments\">{}\
             <p><strong>{}</strong> <a href=\"{}\">{}</a></p>\
             <input type=\"hidden\" name=\"path\" value=\"{}\">{}\
             <p><textarea name=\"body\" rows=\"3\" cols=\"70\" required></textarea></p>\
             <p><button type=\"submit\">{}</button></p></form>",
            pr_url(&ctx, pr.number),
            csrf_field(&ctx.csrf),
            target_label,
            pr_url(&ctx, pr.number),
            i18n::t(&lang, "pulls.comment.cancel"),
            esc(path),
            line_input,
            i18n::t(&lang, "common.comment_submit")
        );
    }
    let mut diff_html = format!("<h2 id=\"pr-diff\">{}</h2>", i18n::t(&lang, "pulls.detail.diff"));
    if !files.is_empty() {
        diff_html.push_str(&format!(
            "<p class=\"diff-summary\">{}{}</p>",
            i18n::tf(
                &lang,
                "pulls.diff.summary",
                &[
                    ("files", &files.len().to_string()),
                    ("additions", &total_add.to_string()),
                    ("deletions", &total_del.to_string()),
                ],
            ),
            if any_folded {
                format!(" {}", i18n::t(&lang, "pulls.diff.large_folded"))
            } else {
                String::new()
            }
        ));
        // View toggle: full context vs changed lines
        // only. The since-review mode rides along when active.
        let since_q = if since_mode { "&since_review=1" } else { "" };
        if changes_only {
            diff_html.push_str(&format!(
                "<p><a href=\"{}?diff=full{}#pr-diff\">{}</a></p>",
                pr_url(&ctx, pr.number),
                since_q,
                i18n::t(&lang, "pulls.diff.show_all")
            ));
        } else {
            diff_html.push_str(&format!(
                "<p><a href=\"{}?diff=changes{}#pr-diff\">{}</a></p>",
                pr_url(&ctx, pr.number),
                since_q,
                i18n::t(&lang, "pulls.diff.show_changes")
            ));
        }
    }
    if since_mode {
        let short = |s: &str| s.chars().take(7).collect::<String>();
        diff_html.push_str(&format!(
            "<p>{} · <a href=\"{}\">{}</a></p>",
            i18n::tf(
                &lang,
                "pulls.review.since_title",
                &[
                    ("from", &short(my_mark.as_deref().unwrap_or(""))),
                    ("to", &short(source_tip.as_deref().unwrap_or(""))),
                ],
            ),
            pr_url(&ctx, pr.number),
            i18n::t(&lang, "pulls.review.full_view")
        ));
        if files.is_empty() {
            diff_html.push_str(&format!(
                "<p>{}</p>",
                i18n::t(&lang, "pulls.review.since_none")
            ));
        }
    } else if mark_moved {
        let count = match (&source_tip, &my_mark) {
            (Some(t), Some(m)) => {
                git_ops::log_messages(&ctx.disk, &[t.clone()], &[m.clone()], 1000).len()
            }
            _ => 0,
        };
        diff_html.push_str(&format!(
            "<p>{} <a href=\"{}?since_review=1#pr-diff\">{}</a></p>",
            i18n::tf(
                &lang,
                "pulls.review.since_banner",
                &[("count", &count.to_string())],
            ),
            pr_url(&ctx, pr.number),
            i18n::t(&lang, "pulls.review.since_view")
        ));
    }
    if files.is_empty() && !since_mode {
        diff_html.push_str(&format!("<p>{}</p>", i18n::t(&lang, "pulls.detail.no_diff")));
    }
    diff_html.push_str(&comment_form);
    for f in &files {
        rendered_paths.insert(f.path.clone());
        // Each file's diff folds independently (<details>) so long
        // diffs stay navigable without JavaScript; files with more
        // than DIFF_FOLD_LINES changed lines start folded.
        let open_attr = if file_changed(f) > DIFF_FOLD_LINES { "" } else { " open" };
        // Per-file change counts ride in the header so
        // a folded file still says how much it changed.
        let file_add = f.lines.iter().filter(|l| l.kind == b'+').count();
        let file_del = f.lines.iter().filter(|l| l.kind == b'-').count();
        diff_html.push_str(&format!(
            "<details class=\"pr-file\"{}><summary class=\"pr-file-head\"><code>{}</code> \
             <span class=\"diff-add\">+{}</span> <span class=\"diff-del\">−{}</span>",
            open_attr,
            esc(&f.path),
            file_add,
            file_del
        ));
        if can_write(&ctx.role) && pr.status == "open" {
            diff_html.push_str(&format!(
                " · <a href=\"{}?cpath={}#pr-diff\">{}</a>",
                pr_url(&ctx, pr.number),
                url_encode(&f.path, true),
                i18n::t(&lang, "pulls.comment.add_file")
            ));
        }
        diff_html.push_str("</summary><table class=\"diff\">");
        let mut shown_anchors: HashSet<Option<i64>> = HashSet::new();
        for ln in &f.lines {
            // Changed-lines-only view: context lines are skipped
            // (their anchored comments fall to the leftover block
            // below the table).
            if changes_only && ln.kind == b' ' {
                continue;
            }
            let class = match ln.kind {
                b'+' => " class=\"add\"",
                b'-' => " class=\"del\"",
                _ => "",
            };
            let sign = ln.kind as char;
            let comment_link = match (ln.new_no, can_write(&ctx.role) && pr.status == "open") {
                (Some(n), true) => format!(
                    "<a href=\"{}?cpath={}&cline={}#pr-diff\" title=\"{}\">💬</a>",
                    pr_url(&ctx, pr.number),
                    url_encode(&f.path, true),
                    n,
                    i18n::t(&lang, "pulls.comment.add_line")
                ),
                _ => String::new(),
            };
            diff_html.push_str(&format!(
                "<tr{}><td class=\"ln\">{}</td><td class=\"ln\">{}</td><td class=\"code\"><span class=\"sign\">{}</span>{}</td><td>{}</td></tr>",
                class,
                ln.old_no.map(|n| n.to_string()).unwrap_or_default(),
                ln.new_no.map(|n| n.to_string()).unwrap_or_default(),
                sign,
                esc(&ln.text),
                comment_link
            ));
            if let Some(n) = ln.new_no {
                if let Some(cs) = by_anchor.get(&(f.path.clone(), Some(n))) {
                    shown_anchors.insert(Some(n));
                    diff_html.push_str(&format!(
                        "<tr class=\"pr-lc\"><td colspan=\"4\">{}</td></tr>",
                        comment_block(&conn, &lctx, cs)
                    ));
                }
            }
        }
        diff_html.push_str("</table>");
        // Line comments whose anchor line was not rendered (the
        // changed-lines-only view) stay visible under the table.
        if changes_only {
            let mut hidden: Vec<&PrComment> = Vec::new();
            for ((path, line), cs) in by_anchor.iter() {
                if path == &f.path && line.is_some() && !shown_anchors.contains(line) {
                    hidden.extend(cs.iter());
                }
            }
            hidden.sort_by_key(|c| c.id);
            if !hidden.is_empty() {
                diff_html.push_str(&comment_block(&conn, &lctx, &hidden));
            }
        }
        if let Some(cs) = by_anchor.get(&(f.path.clone(), None)) {
            diff_html.push_str(&comment_block(&conn, &lctx, cs));
        }
        diff_html.push_str("</details>");
    }
    // Comments anchored to paths that no longer appear in the diff.
    let mut orphan_paths: Vec<&String> = by_anchor
        .keys()
        .map(|(p, _)| p)
        .filter(|p| !rendered_paths.contains(*p))
        .collect();
    orphan_paths.sort();
    orphan_paths.dedup();
    for p in orphan_paths {
        diff_html.push_str(&format!(
            "<details class=\"pr-file\" open><summary class=\"pr-file-head\"><code>{}</code></summary>",
            esc(p)
        ));
        let mut all: Vec<&PrComment> = Vec::new();
        for ((path, _line), cs) in by_anchor.iter().filter(|((path, _), _)| path == p) {
            let _ = path;
            all.extend(cs.iter());
        }
        all.sort_by_key(|c| c.id);
        diff_html.push_str(&comment_block(&conn, &lctx, &all));
        diff_html.push_str("</details>");
    }

    // --- conversation (general comments + reviews) ---
    let general: Vec<&PrComment> = comments.iter().filter(|c| c.path.is_none()).collect();
    let mut conv_html = format!(
        "<h2>{}</h2>",
        i18n::t(&lang, "pulls.detail.conversation")
    );
    if general.is_empty() {
        conv_html.push_str(&format!(
            "<p>{}</p>",
            i18n::t(&lang, "pulls.detail.no_comments")
        ));
    }
    for c in &general {
        let badge = match c.kind.as_str() {
            "approve" => format!(
                " <span class=\"add\">✓ {}</span>",
                i18n::t(&lang, "pulls.review.approved_label")
            ),
            "request_changes" => format!(
                " <span class=\"err\">✗ {}</span>",
                i18n::t(&lang, "pulls.review.changes_label")
            ),
            _ => String::new(),
        };
        conv_html.push_str(&format!(
            "<div class=\"journal\"><p class=\"journal-head\"><strong>{}</strong> · {}{}</p>{}</div>",
            user_label_html(&conn, Some(c.user_id)),
            fmt_ts(c.created_at),
            badge,
            if c.body.trim().is_empty() {
                String::new()
            } else {
                markdown::render_markdown_linked(&c.body, &lctx)
            }
        ));
    }
    drop(conn);

    // --- action forms (comment / review / merge / close) ---
    let mut actions = String::new();
    if pr.status == "open" && can_write(&ctx.role) {
        // Draft toggle: drafts cannot merge until marked
        // ready; converting back to draft also drops any auto-merge
        // reservation (see pull_draft_submit).
        if is_draft {
            actions.push_str(&format!(
                "<form method=\"post\" action=\"{}/ready\">{}\
                 <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
                pr_url(&ctx, pr.number),
                csrf_field(&ctx.csrf),
                i18n::t(&lang, "pulls.draft.to_ready")
            ));
        } else {
            actions.push_str(&format!(
                "<form method=\"post\" action=\"{}/draft\">{}\
                 <p><button type=\"submit\">{}</button></p></form>",
                pr_url(&ctx, pr.number),
                csrf_field(&ctx.csrf),
                i18n::t(&lang, "pulls.draft.to_draft")
            ));
        }
        // Saved-reply picker: a plain GET form (no JavaScript) that
        // reloads this page with ?reply=<id>, pre-filling the
        // comment box below.
        if !my_replies.is_empty() {
            let mut opts = String::new();
            for r in &my_replies {
                opts.push_str(&format!(
                    "<option value=\"{}\">{}</option>",
                    r.id,
                    esc(&r.title)
                ));
            }
            actions.push_str(&format!(
                "<form method=\"get\" action=\"{}\"><p><label>{} \
                 <select name=\"reply\">{}</select></label> \
                 <button type=\"submit\">{}</button></p></form>",
                pr_url(&ctx, pr.number),
                i18n::t(&lang, "replies.choose"),
                opts,
                i18n::t(&lang, "replies.insert")
            ));
        }
        actions.push_str(&format!(
            "<h2>{}</h2><form method=\"post\" action=\"{}/comments\">{}\
             <p><textarea name=\"body\" rows=\"3\" cols=\"70\" required>{}</textarea></p>\
             <p><button type=\"submit\">{}</button></p></form>",
            i18n::t(&lang, "common.comment"),
            pr_url(&ctx, pr.number),
            csrf_field(&ctx.csrf),
            esc(reply_prefill.as_deref().unwrap_or("")),
            i18n::t(&lang, "common.comment_submit")
        ));
        actions.push_str(&format!(
            "<h2>{}</h2><form method=\"post\" action=\"{}/review\">{}\
             <p><textarea name=\"body\" rows=\"3\" cols=\"70\" placeholder=\"{}\"></textarea></p>\
             <p class=\"btn-row\"><button type=\"submit\" name=\"verdict\" value=\"approve\">{}</button> \
             <button type=\"submit\" name=\"verdict\" value=\"request_changes\">{}</button></p></form>",
            i18n::t(&lang, "pulls.review.title"),
            pr_url(&ctx, pr.number),
            csrf_field(&ctx.csrf),
            i18n::t(&lang, "pulls.review.body_placeholder"),
            i18n::t(&lang, "pulls.review.approve"),
            i18n::t(&lang, "pulls.review.request_changes")
        ));
    }
    if pr.status == "open" {
        actions.push_str(&format!(
            "<div class=\"merge-box\"><h2>{}</h2>",
            i18n::t(&lang, "pulls.merge.title")
        ));
        if let Some(kind) = req.query_get("merge_error") {
            let key = match kind {
                "conflict" => "pulls.merge.error_conflict",
                "no_changes" => "pulls.merge.error_no_changes",
                "draft" => "pulls.merge.error_draft",
                "approvals" => "pulls.merge.error_approvals",
                "ci_pending" => "pulls.merge.error_ci_pending",
                "ci_failed" => "pulls.merge.error_ci_failed",
                _ => "pulls.merge.error_failed",
            };
            actions.push_str(&format!(
                "<p class=\"err\" role=\"alert\">{}</p>",
                i18n::t(&lang, key)
            ));
        }
        // Approval progress against the repository's merge rule.
        if merge_state.required_approvals > 0 {
            let mut line = i18n::tf(
                &lang,
                "pulls.merge.approvals",
                &[
                    ("have", &merge_state.approvals.to_string()),
                    ("need", &merge_state.required_approvals.to_string()),
                ],
            );
            if merge_state.approvals >= merge_state.required_approvals {
                line.push_str(&format!(
                    " ✓ {}",
                    i18n::t(&lang, "pulls.merge.approvals_ok")
                ));
            }
            actions.push_str(&format!("<p>{}</p>", esc(&line)));
        }
        // CI checks: the pipeline state for the PR's
        // current head, inside the merge box. Renders nothing when
        // the repository has no CI config at that head.
        actions.push_str(&crate::hayatama_web::pr_checks_html(
            &state,
            &ctx.project,
            &ctx.repo,
            &ctx.disk,
            &pr,
            &lang,
        ));
        // Auto-merge: armed state with a cancel button,
        // or the arming form when the only thing missing is
        // approvals. Drafts cannot arm.
        if let (Some(a), Some(label)) = (&arm, &arm_user_label) {
            let method_label = if a.method == "squash" {
                i18n::t(&lang, "pulls.merge.method_squash")
            } else {
                i18n::t(&lang, "pulls.merge.method_merge")
            };
            actions.push_str(&format!(
                "<p>{}</p>",
                i18n::tf(
                    &lang,
                    "pulls.auto_merge.armed",
                    &[
                        ("method", &esc(&method_label)),
                        ("user", label),
                    ],
                )
            ));
            if can_write(&ctx.role) {
                actions.push_str(&format!(
                    "<form method=\"post\" action=\"{}/auto-merge/cancel\">{}\
                     <p><button type=\"submit\">{}</button></p></form>",
                    pr_url(&ctx, pr.number),
                    csrf_field(&ctx.csrf),
                    i18n::t(&lang, "pulls.auto_merge.cancel")
                ));
            }
        } else if can_write(&ctx.role)
            && !is_draft
            && merge_state.blockers.iter().all(|b| {
                matches!(
                    b,
                    db::MergeBlocker::ApprovalsMissing { .. } | db::MergeBlocker::CiPending
                )
            })
        {
            actions.push_str(&format!(
                "<form method=\"post\" action=\"{}/auto-merge\">{}\
                 <p><label><input type=\"radio\" name=\"method\" value=\"merge\" checked> {}</label> \
                 <label><input type=\"radio\" name=\"method\" value=\"squash\"> {}</label></p>\
                 <p><button type=\"submit\">{}</button></p></form>",
                pr_url(&ctx, pr.number),
                csrf_field(&ctx.csrf),
                i18n::t(&lang, "pulls.merge.method_merge"),
                i18n::t(&lang, "pulls.merge.method_squash"),
                i18n::t(&lang, "pulls.auto_merge.arm")
            ));
        }
        if ctx.user.is_ai && !ctx.project.ai_merge_allowed {
            actions.push_str(&format!(
                "<p>{}</p>",
                i18n::t(&lang, "pulls.merge.ai_disabled")
            ));
        } else if can_write(&ctx.role) {
            actions.push_str(&format!(
                "<div class=\"btn-row\"><form method=\"post\" action=\"{}/merge\">{}\
                 <p><label><input type=\"radio\" name=\"method\" value=\"merge\" checked> {}</label> \
                 <label><input type=\"radio\" name=\"method\" value=\"squash\"> {}</label></p>\
                 <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>\
                 <form method=\"post\" action=\"{}/close\">{}\
                 <p><button type=\"submit\">{}</button></p></form></div>",
                pr_url(&ctx, pr.number),
                csrf_field(&ctx.csrf),
                i18n::t(&lang, "pulls.merge.method_merge"),
                i18n::t(&lang, "pulls.merge.method_squash"),
                i18n::t(&lang, "pulls.merge.submit"),
                pr_url(&ctx, pr.number),
                csrf_field(&ctx.csrf),
                i18n::t(&lang, "pulls.close")
            ));
        }
        actions.push_str("</div>");
    }
    if pr.status == "closed" && can_write(&ctx.role) {
        actions.push_str(&format!(
            "<form method=\"post\" action=\"{}/reopen\">{}\
             <p><button type=\"submit\">{}</button></p></form>",
            pr_url(&ctx, pr.number),
            csrf_field(&ctx.csrf),
            i18n::t(&lang, "pulls.reopen")
        ));
    }
    // After a merge, offer to delete the source branch (optional,
    // explicit action — never automatic). The button only appears
    // while the branch still exists and is deletable; the submit
    // handler re-checks every condition server-side.
    if pr.status == "merged"
        && can_write(&ctx.role)
        && pr.source_branch != ctx.repo.default_branch
        && git_ops::branch_tip(&ctx.disk, &pr.source_branch).is_some()
    {
        actions.push_str(&format!(
            "<h2>{}</h2><form method=\"post\" action=\"{}/delete-branch\">{}\
             <p>{}</p><p><button type=\"submit\" class=\"btn-danger\">{}</button></p></form>",
            i18n::t(&lang, "pulls.branch.title"),
            pr_url(&ctx, pr.number),
            csrf_field(&ctx.csrf),
            i18n::tf(
                &lang,
                "pulls.branch.note",
                &[("branch", &esc(&pr.source_branch))],
            ),
            i18n::t(&lang, "pulls.branch.delete")
        ));
    }

    let ptabs = crate::web::project_tabs(&state, &lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{crumbs}{ptabs}{header}<h2>#{number} {title}</h2>{meta}{reviewers}{body_html}{linked}{diff}{conv}{actions}",
        crumbs = repo_crumbs(
            &ctx,
            vec![
                (
                    i18n::t(&lang, "pulls.title"),
                    format!("/{}/{}/pulls", ctx.project.key, ctx.repo.name),
                ),
                (format!("#{}", pr.number), pr_url(&ctx, pr.number)),
            ],
        ),
        ptabs = ptabs,
        header = header(&ctx),
        number = pr.number,
        title = esc(&pr.title),
        meta = meta,
        reviewers = reviewers_html,
        body_html = body_html,
        linked = linked_html,
        diff = diff_html,
        conv = conv_html,
        actions = actions
    );
    let title = format!("#{} {}", pr.number, pr.title);
    web::page(&title, Some(&ctx.user), &ctx.csrf, &body)
}

// ---------- comment / review submits ----------

fn check_open_write(
    state: &AppState,
    req: &Request,
) -> Result<(Ctx, PullRequest, HashMap<String, String>), Response> {
    let ctx = load(state, req)?;
    if !can_write(&ctx.role) {
        return Err(web::forbidden());
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return Err(web::forbidden());
    }
    let pr = load_pr(state, &ctx, req)?;
    if pr.status != "open" {
        return Err(err_page(
            &ctx.user,
            &ctx.csrf,
            400,
            &i18n::t(&ctx.user.locale, "pulls.error.not_open"),
        ));
    }
    Ok((ctx, pr, form))
}

/// What a PR comment's quick-action lines ask for:
/// `/close`, `/draft`, or `/ready`.
pub(crate) struct PrQuickActions {
    /// The comment text with every action line removed.
    pub remaining: String,
    pub close: bool,
    /// Draft-state change from the last `/draft` (Some(true)) or
    /// `/ready` (Some(false)) line, in comment order.
    pub draft: Option<bool>,
}

/// Quick actions supported in PR comments:
/// a line that is exactly `/close` closes the PR,
/// `/draft` turns it into a draft and `/ready` marks it ready for
/// review; action lines are removed from the stored comment.
pub(crate) fn split_pr_quick_actions(body: &str) -> PrQuickActions {
    let mut kept: Vec<&str> = Vec::new();
    let mut close = false;
    let mut draft: Option<bool> = None;
    for line in body.lines() {
        match line.trim() {
            "/close" => close = true,
            "/draft" => draft = Some(true),
            "/ready" => draft = Some(false),
            _ => kept.push(line),
        }
    }
    PrQuickActions {
        remaining: kept.join("\n").trim().to_string(),
        close,
        draft,
    }
}

/// Apply the state changes a quick-action comment asked for
/// (shared by the web and API comment paths). Closing wins over a
/// draft toggle in the same comment; turning a PR into a draft
/// voids an armed auto-merge, exactly like the draft button.
pub(crate) fn apply_pr_quick_actions(conn: &db::Connection, pr: &PullRequest, qa: &PrQuickActions) {
    if qa.close {
        let _ = db::clear_auto_merge(conn, pr.id);
        let _ = db::set_pr_status(conn, pr.id, "closed");
        return;
    }
    if let Some(draft) = qa.draft {
        let _ = db::set_pr_draft(conn, pr.id, draft);
        if draft {
            let _ = db::clear_auto_merge(conn, pr.id);
        }
    }
}

pub async fn pull_comment_submit(state: AppState, req: Request) -> Response {
    let (ctx, pr, form) = match check_open_write(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = field(&form, "body");
    let qa = split_pr_quick_actions(&body);
    if qa.remaining.is_empty() && !qa.close && qa.draft.is_none() {
        return err_page(
            &ctx.user,
            &ctx.csrf,
            400,
            &i18n::t(&ctx.user.locale, "issue.error.comment_required"),
        );
    }
    {
        let conn = state.db.lock().unwrap();
        if !qa.remaining.is_empty() {
            let _ = db::add_pr_comment(
                &conn, pr.id, ctx.user.id, None, None, "comment", &qa.remaining,
            );
            // Notifications: mentions in the comment.
            crate::kotoshironushi::mentions_pr(&state, &conn, &pr, &ctx.user, &qa.remaining);
        }
        apply_pr_quick_actions(&conn, &pr, &qa);
    }
    web::redirect(&pr_url(&ctx, pr.number))
}

pub async fn pull_line_comment_submit(state: AppState, req: Request) -> Response {
    let (ctx, pr, form) = match check_open_write(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let path = field(&form, "path");
    let line: Option<i64> = field(&form, "line").parse().ok().filter(|n| *n > 0);
    let body = field(&form, "body");
    if path.trim().is_empty() || body.trim().is_empty() {
        return err_page(
            &ctx.user,
            &ctx.csrf,
            400,
            &i18n::t(&ctx.user.locale, "issue.error.comment_required"),
        );
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::add_pr_comment(
            &conn,
            pr.id,
            ctx.user.id,
            Some(path.trim()),
            line,
            "comment",
            body.trim(),
        );
        // Notifications: mentions in the line comment.
        crate::kotoshironushi::mentions_pr(&state, &conn, &pr, &ctx.user, body.trim());
    }
    web::redirect(&format!("{}#pr-diff", pr_url(&ctx, pr.number)))
}

pub async fn pull_review_submit(state: AppState, req: Request) -> Response {
    let (ctx, pr, form) = match check_open_write(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let verdict = field(&form, "verdict");
    let kind = match verdict.as_str() {
        "approve" => "approve",
        "request_changes" => "request_changes",
        _ => {
            return err_page(
                &ctx.user,
                &ctx.csrf,
                400,
                &i18n::t(&ctx.user.locale, "pulls.error.verdict_invalid"),
            )
        }
    };
    let body = field(&form, "body");
    {
        let conn = state.db.lock().unwrap();
        let _ = db::add_pr_comment(&conn, pr.id, ctx.user.id, None, None, kind, body.trim());
        // Record the reviewed head for the "since last review"
        // diff.
        if let Some(head) = git_ops::branch_tip(&ctx.disk, &pr.source_branch) {
            let _ = db::set_review_mark(&conn, pr.id, ctx.user.id, &head);
        }
    }
    // An approval may complete an armed auto-merge.
    attempt_auto_merge(&state, pr.id);
    web::redirect(&pr_url(&ctx, pr.number))
}

// ---------- close / reopen ----------

pub async fn pull_close_submit(state: AppState, req: Request) -> Response {
    let (ctx, pr, _form) = match check_open_write(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::clear_auto_merge(&conn, pr.id);
        let _ = db::set_pr_status(&conn, pr.id, "closed");
    }
    web::redirect(&pr_url(&ctx, pr.number))
}

pub async fn pull_reopen_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let pr = match load_pr(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if pr.status == "closed" {
        {
            let conn = state.db.lock().unwrap();
            let _ = db::set_pr_status(&conn, pr.id, "open");
        }
        // CI trigger: reopening re-runs the PR pipeline.
        crate::hayatama::on_pr_changed(&state, &pr, ctx.user.id);
    }
    web::redirect(&pr_url(&ctx, pr.number))
}

// ---------- merge ----------

pub(crate) enum MergeFail {
    Conflict,
    NoChanges,
    Failed,
}

/// Perform the merge with git plumbing and move the target ref.
/// Returns the new commit id on success. Shared by the web UI and the
/// REST API so both enforce identical merge semantics; the
/// per-project AI merge permission is checked by the callers.
pub(crate) fn perform_merge_for(
    disk: &std::path::Path,
    pr: &PullRequest,
    method: &str,
    user: &User,
) -> Result<String, MergeFail> {
    let target_tip = git_ops::branch_tip(disk, &pr.target_branch).ok_or(MergeFail::Failed)?;
    let source_tip = git_ops::branch_tip(disk, &pr.source_branch).ok_or(MergeFail::Failed)?;
    let base = git_ops::merge_base(disk, &target_tip, &source_tip).ok_or(MergeFail::Failed)?;
    if base == source_tip {
        return Err(MergeFail::NoChanges);
    }
    let tree = match git_ops::merge_tree(disk, &target_tip, &source_tip) {
        Ok(MergeTree::Clean(t)) => t,
        Ok(MergeTree::Conflict) => return Err(MergeFail::Conflict),
        Err(_) => return Err(MergeFail::Failed),
    };
    let (parents, message) = if method == "squash" {
        let mut msg = format!("{} (#{})", pr.title, pr.number);
        if !pr.body.trim().is_empty() {
            msg.push_str("\n\n");
            msg.push_str(pr.body.trim());
        }
        (vec![target_tip.clone()], msg)
    } else {
        (
            vec![target_tip.clone(), source_tip.clone()],
            format!(
                "Merge branch '{}' into {}\n\nPR #{}: {}",
                pr.source_branch, pr.target_branch, pr.number, pr.title
            ),
        )
    };
    let name = if user.display_name.trim().is_empty() {
        user.login.clone()
    } else {
        user.display_name.clone()
    };
    let email = format!("{}@okuninushi.local", user.login);
    let new_commit = git_ops::commit_tree(disk, &tree, &parents, &message, &name, &email)
        .map_err(|_| MergeFail::Failed)?;
    git_ops::update_ref(
        disk,
        &format!("refs/heads/{}", pr.target_branch),
        &new_commit,
        &target_tip,
    )
    .map_err(|_| MergeFail::Failed)?;
    Ok(new_commit)
}

fn perform_merge(ctx: &Ctx, pr: &PullRequest, method: &str) -> Result<String, MergeFail> {
    perform_merge_for(&ctx.disk, pr, method, &ctx.user)
}

pub async fn pull_merge_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    // AI accounts may merge by default; when the project admin has
    // disabled AI merging for this project (DESIGN.md 5.7), AI users
    // are refused here even if they otherwise hold a writer role.
    if ctx.user.is_ai && !ctx.project.ai_merge_allowed {
        return err_page(
            &ctx.user,
            &ctx.csrf,
            403,
            &i18n::t(&ctx.user.locale, "pulls.merge.ai_disabled"),
        );
    }
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let pr = match load_pr(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if pr.status != "open" {
        return err_page(
            &ctx.user,
            &ctx.csrf,
            400,
            &i18n::t(&ctx.user.locale, "pulls.error.not_open"),
        );
    }
    // The mergeability decision itself lives in db::merge_check
    // — shared with the API and the auto-merge attempt.
    let check = {
        let conn = state.db.lock().unwrap();
        db::merge_check(&conn, &pr, &ctx.project, &ctx.user, &ctx.disk).ok()
    };
    if let Some(check) = &check {
        if check
            .blockers
            .iter()
            .any(|b| matches!(b, db::MergeBlocker::Draft))
        {
            return web::redirect(&format!(
                "{}?merge_error=draft",
                pr_url(&ctx, pr.number)
            ));
        }
        if check
            .blockers
            .iter()
            .any(|b| matches!(b, db::MergeBlocker::ApprovalsMissing { .. }))
        {
            return web::redirect(&format!(
                "{}?merge_error=approvals",
                pr_url(&ctx, pr.number)
            ));
        }
        if check
            .blockers
            .iter()
            .any(|b| matches!(b, db::MergeBlocker::CiPending))
        {
            return web::redirect(&format!(
                "{}?merge_error=ci_pending",
                pr_url(&ctx, pr.number)
            ));
        }
        if check
            .blockers
            .iter()
            .any(|b| matches!(b, db::MergeBlocker::CiFailed))
        {
            return web::redirect(&format!(
                "{}?merge_error=ci_failed",
                pr_url(&ctx, pr.number)
            ));
        }
    }
    let method = match field(&form, "method").as_str() {
        "squash" => "squash",
        _ => "merge",
    };
    match perform_merge(&ctx, &pr, method) {
        Ok(new_commit) => {
            {
                let conn = state.db.lock().unwrap();
                let _ = db::clear_auto_merge(&conn, pr.id);
                let _ = db::set_pr_merged(&conn, pr.id, ctx.user.id, method);
            }
            crate::sarutahiko::emit(crate::sarutahiko::Event::pull(
                "pull.merged",
                ctx.project.id,
                ctx.user.id,
                pr.id,
            ));
            crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::pull(
                "pull_request.merged",
                ctx.project.id,
                ctx.user.id,
                pr.id,
            ));
            // CI trigger: merges bypass receive-pack, so
            // the push pipeline for the target branch starts here.
            crate::hayatama::on_merge_completed(&state, &pr, &new_commit, &ctx.user);
            // Automation: PR-merge transition rules.
            crate::automation::on_pr_merged(&state, &pr, &ctx.user);
            web::redirect(&pr_url(&ctx, pr.number))
        }
        Err(kind) => {
            let q = match kind {
                MergeFail::Conflict => "conflict",
                MergeFail::NoChanges => "no_changes",
                MergeFail::Failed => "failed",
            };
            web::redirect(&format!("{}?merge_error={}", pr_url(&ctx, pr.number), q))
        }
    }
}

// ---------- draft toggle / auto-merge ----------

async fn set_draft(state: AppState, req: Request, draft: bool) -> Response {
    let (ctx, pr, _form) = match check_open_write(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_pr_draft(&conn, pr.id, draft);
        if draft {
            // A draft cannot merge, so an armed auto-merge is void.
            let _ = db::clear_auto_merge(&conn, pr.id);
        }
    }
    web::redirect(&pr_url(&ctx, pr.number))
}

pub async fn pull_draft_submit(state: AppState, req: Request) -> Response {
    set_draft(state, req, true).await
}

pub async fn pull_ready_submit(state: AppState, req: Request) -> Response {
    set_draft(state, req, false).await
}

pub async fn pull_auto_merge_arm(state: AppState, req: Request) -> Response {
    let (ctx, pr, form) = match check_open_write(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let method = match field(&form, "method").as_str() {
        "squash" => "squash",
        _ => "merge",
    };
    // Arming is allowed only when the remaining blockers are all
    // things that can still resolve themselves — missing approvals,
    // or a required CI pipeline that has not finished.
    // With no blockers at all, the attempt below merges at once.
    let verdict = {
        let conn = state.db.lock().unwrap();
        match db::merge_check(&conn, &pr, &ctx.project, &ctx.user, &ctx.disk) {
            Ok(check) => {
                if check
                    .blockers
                    .iter()
                    .any(|b| matches!(b, db::MergeBlocker::Draft))
                {
                    "draft"
                } else if check
                    .blockers
                    .iter()
                    .any(|b| matches!(b, db::MergeBlocker::CiFailed))
                {
                    "ci_failed"
                } else if check.blockers.iter().all(|b| {
                    matches!(
                        b,
                        db::MergeBlocker::ApprovalsMissing { .. }
                            | db::MergeBlocker::CiPending
                    )
                }) {
                    "ok"
                } else {
                    "failed"
                }
            }
            Err(_) => "failed",
        }
    };
    if verdict != "ok" {
        return web::redirect(&format!(
            "{}?merge_error={}",
            pr_url(&ctx, pr.number),
            verdict
        ));
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_auto_merge(&conn, pr.id, ctx.user.id, method);
    }
    attempt_auto_merge(&state, pr.id);
    web::redirect(&pr_url(&ctx, pr.number))
}

pub async fn pull_auto_merge_cancel(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let pr = match load_pr(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::clear_auto_merge(&conn, pr.id);
    }
    web::redirect(&pr_url(&ctx, pr.number))
}

/// Try to execute an armed auto-merge. Called after every event
/// that can complete the approvals (a review verdict, web or API)
/// and right after arming. The merge runs as the user who armed it
/// (their writer role is re-checked), and mergeability is decided
/// by db::merge_check — the same function the manual paths use.
pub(crate) fn attempt_auto_merge(state: &AppState, pr_id: i64) {
    attempt_auto_merge_inner(state, pr_id, false);
}

/// CI-triggered variant: a pipeline reaching a terminal
/// state re-evaluates armed auto-merges for its head SHA, and a
/// merge executed from this trigger says so on the PR.
pub(crate) fn attempt_auto_merge_ci(state: &AppState, pr_id: i64) {
    attempt_auto_merge_inner(state, pr_id, true);
}

fn attempt_auto_merge_inner(state: &AppState, pr_id: i64, ci_triggered: bool) {
    struct Job {
        arm: db::AutoMergeArm,
        pr: PullRequest,
        project: Project,
        disk: std::path::PathBuf,
        actor: User,
    }
    let job = {
        let conn = state.db.lock().unwrap();
        let arm = match db::auto_merge_arm(&conn, pr_id) {
            Ok(Some(a)) => a,
            _ => return,
        };
        let pr = match db::pr_by_id(&conn, pr_id) {
            Ok(Some(p)) => p,
            _ => return,
        };
        let repo = match db::repo_by_id(&conn, pr.repository_id) {
            Ok(Some(r)) => r,
            _ => return,
        };
        let project = match db::project_by_id(&conn, repo.project_id) {
            Ok(Some(p)) => p,
            _ => return,
        };
        let actor = match db::user_by_id(&conn, arm.requested_by) {
            Ok(Some(u)) => u,
            _ => return,
        };
        // The arming user must still be allowed to merge.
        let role = db::member_role(&conn, project.id, &actor)
            .ok()
            .flatten()
            .unwrap_or_default();
        if !can_write(&role) {
            let _ = db::clear_auto_merge(&conn, pr_id);
            return;
        }
        let disk = state.config.repos_dir.join(&repo.disk_path);
        let check = match db::merge_check(&conn, &pr, &project, &actor, &disk) {
            Ok(c) => c,
            Err(_) => return,
        };
        if !check.mergeable() {
            // Still waiting — for approvals, or for a required CI
            // pipeline that has not finished: stay armed.
            // Anything else (draft, closed, AI disabled) voids the
            // arm, and a failed CI run voids it WITH a note on the
            // PR, so the failure is never silent.
            let waiting = check.blockers.iter().all(|b| {
                matches!(
                    b,
                    db::MergeBlocker::ApprovalsMissing { .. } | db::MergeBlocker::CiPending
                )
            });
            if waiting {
                return;
            }
            let ci_failed = check
                .blockers
                .iter()
                .any(|b| matches!(b, db::MergeBlocker::CiFailed));
            let _ = db::clear_auto_merge(&conn, pr_id);
            if ci_failed {
                let note = i18n::t(&actor.locale, "ci.auto_merge.failed_note");
                let _ = db::add_pr_comment(
                    &conn, pr_id, actor.id, None, None, "comment", &note,
                );
            }
            return;
        }
        Job { arm, pr, project, disk, actor }
    };
    match perform_merge_for(&job.disk, &job.pr, &job.arm.method, &job.actor) {
        Ok(new_commit) => {
            {
                let conn = state.db.lock().unwrap();
                let _ = db::set_pr_merged(&conn, job.pr.id, job.actor.id, &job.arm.method);
                let _ = db::clear_auto_merge(&conn, job.pr.id);
                if ci_triggered {
                    // The merge happened because CI went green;
                    // record that on the PR (DESIGN.md 5.10).
                    let note = i18n::t(&job.actor.locale, "ci.auto_merge.done_note");
                    let _ = db::add_pr_comment(
                        &conn,
                        job.pr.id,
                        job.actor.id,
                        None,
                        None,
                        "comment",
                        &note,
                    );
                }
            }
            crate::sarutahiko::emit(crate::sarutahiko::Event::pull(
                "pull.merged",
                job.project.id,
                job.actor.id,
                job.pr.id,
            ));
            crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::pull(
                "pull_request.merged",
                job.project.id,
                job.actor.id,
                job.pr.id,
            ));
            // CI trigger: the merge result gets its own
            // push pipeline for the target branch.
            crate::hayatama::on_merge_completed(state, &job.pr, &new_commit, &job.actor);
            // Automation: PR-merge transition rules.
            crate::automation::on_pr_merged(state, &job.pr, &job.actor);
        }
        Err(kind) => {
            // A failed auto-merge disarms and says so on the PR, so
            // the failure is never silent.
            let reason_key = match kind {
                MergeFail::Conflict => "pulls.merge.error_conflict",
                MergeFail::NoChanges => "pulls.merge.error_no_changes",
                MergeFail::Failed => "pulls.merge.error_failed",
            };
            let lang = &job.actor.locale;
            let note = i18n::tf(
                lang,
                "pulls.auto_merge.failed_note",
                &[("reason", &i18n::t(lang, reason_key))],
            );
            let conn = state.db.lock().unwrap();
            let _ = db::clear_auto_merge(&conn, job.pr.id);
            let _ = db::add_pr_comment(
                &conn,
                job.pr.id,
                job.actor.id,
                None,
                None,
                "comment",
                &note,
            );
        }
    }
}

// ---------- reviewers / post-merge branch cleanup ----------

/// Assign a reviewer to an open PR. The reviewer must be a project
/// member (any role — reviewing is a read-side activity; verdicts
/// themselves still require a writer role via the review form).
pub async fn pull_reviewer_add(state: AppState, req: Request) -> Response {
    let (ctx, pr, form) = match check_open_write(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let user_id: i64 = field(&form, "user_id").parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        let is_member = db::members_with_ids(&conn, ctx.project.id)
            .map(|ms| ms.iter().any(|(uid, _, _, _)| *uid == user_id))
            .unwrap_or(false);
        if !is_member {
            return err_page(
                &ctx.user,
                &ctx.csrf,
                400,
                &i18n::t(&ctx.user.locale, "pulls.reviewers.error.not_member"),
            );
        }
        let _ = db::add_pr_reviewer(&conn, pr.id, user_id);
        // Notifications: the review request itself.
        crate::kotoshironushi::review_requested(&state, &conn, &pr, &ctx.user, user_id);
    }
    web::redirect(&pr_url(&ctx, pr.number))
}

pub async fn pull_reviewer_remove(state: AppState, req: Request) -> Response {
    let (ctx, pr, form) = match check_open_write(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let user_id: i64 = field(&form, "user_id").parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        let _ = db::remove_pr_reviewer(&conn, pr.id, user_id);
    }
    web::redirect(&pr_url(&ctx, pr.number))
}

/// Delete the source branch of a merged PR. Every condition is
/// re-checked here (the button on the detail page is only a hint):
/// the PR must be merged, the branch must not be the repository
/// default, and no other open PR may still use it as source or
/// target.
pub async fn pull_delete_branch_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let pr = match load_pr(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let err = |key: &str| err_page(&ctx.user, &ctx.csrf, 400, &i18n::t(lang, key));
    if pr.status != "merged" {
        return err("pulls.branch.error.not_merged");
    }
    if pr.source_branch == ctx.repo.default_branch {
        return err("pulls.branch.error.default");
    }
    if git_ops::branch_tip(&ctx.disk, &pr.source_branch).is_none() {
        // Already gone (update-ref -d would silently succeed).
        return err("pulls.branch.error.failed");
    }
    {
        let conn = state.db.lock().unwrap();
        let open = db::list_pull_requests(&conn, ctx.repo.id, Some("open"))
            .unwrap_or_default();
        let in_use = open.iter().any(|o| {
            o.id != pr.id
                && (o.source_branch == pr.source_branch || o.target_branch == pr.source_branch)
        });
        if in_use {
            return err("pulls.branch.error.in_use");
        }
    }
    match git_ops::delete_branch(&ctx.disk, &pr.source_branch) {
        Ok(()) => web::redirect(&pr_url(&ctx, pr.number)),
        Err(_) => err("pulls.branch.error.failed"),
    }
}
