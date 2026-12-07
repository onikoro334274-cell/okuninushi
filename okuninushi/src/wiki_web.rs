//! Wiki (knowledge base) web UI and project cross search
//! (DESIGN.md sections 5.4 and 8).
//!
//! Pages are versioned: every edit, rename, reparenting and rollback
//! appends a new row to wiki_versions. Bodies render through the
//! The Markdown renderer supports `[[page]]` / `#n` cross
//! references, `![[file]]` attachment embeds and a heading TOC.
//! Attachments are stored on disk under
//! `<data_dir>/wiki_files/<page_id>/` and uploaded through a small
//! hand-rolled multipart parser (kunitokotachi has no multipart support).

use kunitokotachi::{Request, Response};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::futsunushi;
use crate::db::{self, Project, User, WikiAttachment, WikiPage};
use crate::i18n;
use crate::markdown::{self, LinkCtx};
use crate::web::{self, csrf_field, error_summary, esc, field, field_error, fmt_ts, url_encode, FormError};
use crate::AppState;

const MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024;

// ---------- shared helpers ----------

fn can_write(role: &str) -> bool {
    role == "admin" || role == "developer"
}

struct Ctx {
    user: User,
    project: Project,
    role: String,
    csrf: String,
}

fn load(state: &AppState, req: &Request) -> Result<Ctx, Response> {
    let user = web::require_user(state, &req.headers)?;
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = web::load_project_for(state, &user, &key).ok_or_else(web::not_found)?;
    Ok(Ctx {
        user,
        project,
        role,
        csrf: futsunushi::csrf_token(&req.headers),
    })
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

fn user_label(conn: &db::Connection, id: i64) -> String {
    match db::user_by_id(conn, id).ok().flatten() {
        Some(u) => web::user_label_text(&u.display_name, &u.login),
        None => "－".to_string(),
    }
}

/// Breadcrumb items for the Wiki section: the "Wiki" index link
/// first (the label matches the hardcoded one used across these
/// pages), then the caller's tail.
fn wiki_crumbs(ctx: &Ctx, tail: Vec<(String, String)>) -> String {
    let lang = &ctx.user.locale;
    let mut items = vec![("Wiki".to_string(), format!("/{}/wiki", ctx.project.key))];
    items.extend(tail);
    crate::web::project_crumbs(lang, &ctx.project, items)
}

fn page_url(key: &str, title: &str) -> String {
    format!("/{}/wiki/{}", key, url_encode(title, false))
}

fn valid_title(raw: &str, lang: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(i18n::t(lang, "wiki.error.title_required"));
    }
    if t.chars().count() > 100 {
        return Err(i18n::t(lang, "wiki.error.title_too_long"));
    }
    if t.contains('/') || t.contains('\\') || t.chars().any(|c| c.is_control()) {
        return Err(i18n::t(lang, "wiki.error.title_invalid_chars"));
    }
    if t == "new" {
        return Err(i18n::t(lang, "wiki.error.title_reserved"));
    }
    Ok(t.to_string())
}

/// Validate a chosen parent page: same project, not the page itself,
/// and no cycle when walking up from it.
fn check_parent(
    conn: &db::Connection,
    project_id: i64,
    parent_id: Option<i64>,
    self_id: Option<i64>,
    lang: &str,
) -> Result<Option<i64>, String> {
    let Some(pid) = parent_id else {
        return Ok(None);
    };
    let parent = db::wiki_page_by_id(conn, pid)
        .ok()
        .flatten()
        .filter(|p| p.project_id == project_id)
        .ok_or_else(|| i18n::t(lang, "wiki.error.parent_other_project"))?;
    if Some(parent.id) == self_id {
        return Err(i18n::t(lang, "wiki.error.parent_self"));
    }
    if let Some(me) = self_id {
        let mut cur = Some(parent.id);
        let mut guard = 0;
        while let Some(cid) = cur {
            if cid == me {
                return Err(i18n::t(lang, "wiki.error.parent_cycle"));
            }
            guard += 1;
            if guard > 100 {
                break;
            }
            cur = db::wiki_page_by_id(conn, cid)
                .ok()
                .flatten()
                .and_then(|p| p.parent_id);
        }
    }
    Ok(Some(parent.id))
}

fn parent_options(
    lang: &str,
    pages: &[WikiPage],
    current: Option<i64>,
    exclude_id: Option<i64>,
) -> String {
    let mut out = format!(
        "<option value=\"\"{}>{}</option>",
        if current.is_none() { " selected" } else { "" },
        i18n::t(lang, "common.none")
    );
    for p in pages {
        if Some(p.id) == exclude_id {
            continue;
        }
        let sel = if current == Some(p.id) { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            p.id,
            sel,
            esc(&p.title)
        ));
    }
    out
}

fn load_page(state: &AppState, ctx: &Ctx, req: &Request) -> Result<WikiPage, Response> {
    let title = req.param("title").unwrap_or("").to_string();
    let conn = state.db.lock().unwrap();
    db::wiki_page_by_title(&conn, ctx.project.id, &title)
        .ok()
        .flatten()
        .ok_or_else(web::not_found)
}

/// A deleted (tombstoned) page keeps its history readable but must
/// not be edited, rolled back or given new attachments until it is
/// restored. Returns Err(response) when the page is deleted.
fn ensure_not_deleted(state: &AppState, ctx: &Ctx, page: &WikiPage) -> Result<(), Response> {
    let deleted = {
        let conn = state.db.lock().unwrap();
        db::wiki_deletion(&conn, page.id).ok().flatten().is_some()
    };
    if deleted {
        let msg = i18n::t(&ctx.user.locale, "wiki.error.deleted");
        Err(err_page(&ctx.user, &ctx.csrf, 400, &msg))
    } else {
        Ok(())
    }
}

/// Build the cross-reference context for rendering this project's text.
fn build_link_ctx(
    conn: &db::Connection,
    ctx: &Ctx,
    page: Option<&WikiPage>,
) -> LinkCtx {
    let pages = db::list_wiki_pages(conn, ctx.project.id).unwrap_or_default();
    let wiki_titles: HashSet<String> = pages.iter().map(|p| p.title.clone()).collect();
    let issue_numbers: HashSet<i64> = db::all_issues(conn, ctx.project.id)
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.number)
        .collect();
    let mut attachments: HashMap<String, (i64, bool)> = HashMap::new();
    if let Some(p) = page {
        for a in db::list_wiki_attachments(conn, p.id).unwrap_or_default() {
            attachments.insert(
                a.orig_name.clone(),
                (a.id, a.content_type.starts_with("image/")),
            );
        }
    }
    LinkCtx {
        project_key: ctx.project.key.clone(),
        wiki_titles,
        issue_numbers,
        page_title: page.map(|p| p.title.clone()),
        attachments,
    }
}

// ---------- index ----------

fn tree_html(lang: &str, pages: &[WikiPage], parent: Option<i64>, key: &str, depth: usize) -> String {
    if depth > 20 {
        return String::new();
    }
    // Roots are pages without a parent, plus orphans whose parent is
    // gone (deleted), so nothing becomes unreachable.
    let children: Vec<&WikiPage> = match parent {
        Some(pid) => pages.iter().filter(|p| p.parent_id == Some(pid)).collect(),
        None => pages
            .iter()
            .filter(|p| match p.parent_id {
                None => true,
                Some(pid) => !pages.iter().any(|q| q.id == pid),
            })
            .collect(),
    };
    if children.is_empty() {
        return String::new();
    }
    let mut out = String::from("<ul class=\"wiki-tree\">");
    for p in children {
        let meta = i18n::tf(
            lang,
            "wiki.tree_meta",
            &[
                ("version", &p.current_version.to_string()),
                ("date", &fmt_ts(p.updated_at)),
            ],
        );
        out.push_str(&format!(
            "<li><a href=\"{}\">{}</a><span class=\"tree-meta\">{}</span>{}</li>",
            page_url(key, &p.title),
            esc(&p.title),
            esc(&meta),
            tree_html(lang, pages, Some(p.id), key, depth + 1)
        ));
    }
    out.push_str("</ul>");
    out
}

pub async fn wiki_index_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let pages = {
        let conn = state.db.lock().unwrap();
        db::list_wiki_pages(&conn, ctx.project.id).unwrap_or_default()
    };
    let lang = &ctx.user.locale;
    let new_link = if can_write(&ctx.role) {
        format!(
            "<p><a href=\"/{}/wiki/new\">{}</a></p>",
            esc(&ctx.project.key),
            i18n::t(lang, "wiki.new")
        )
    } else {
        String::new()
    };
    let listing = if pages.is_empty() {
        format!("<div class=\"blankslate\"><p>{}</p></div>", i18n::t(lang, "wiki.empty"))
    } else {
        tree_html(lang, &pages, None, &ctx.project.key, 0)
    };
    let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "wiki");
    let body = format!(
        "{crumbs}<h1>{}</h1>{new_link}{listing}",
        i18n::tf(lang, "wiki.index_heading", &[("project", &esc(&ctx.project.name))]),
        new_link = new_link,
        listing = listing,
        crumbs = wiki_crumbs(&ctx, vec![]),
    );
    web::page_project("Wiki", Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

// ---------- create / edit ----------

/// The values a wiki page form renders with; on a validation
/// failure they are the submitted ones, so a long body is never
/// lost to a bad title.
struct WikiFormValues {
    title: String,
    body: String,
    parent_id: Option<i64>,
    comment: String,
}

impl WikiFormValues {
    fn from_form(form: &HashMap<String, String>) -> Self {
        WikiFormValues {
            title: field(form, "title"),
            body: field(form, "body"),
            parent_id: field(form, "parent_id").trim().parse::<i64>().ok(),
            comment: field(form, "comment"),
        }
    }
}

fn page_form(
    ctx: &Ctx,
    pages: &[WikiPage],
    exclude_id: Option<i64>,
    values: &WikiFormValues,
    errors: &[FormError],
    action: &str,
) -> String {
    let lang = &ctx.user.locale;
    format!(
        "<form method=\"post\" action=\"{action}\" class=\"vform\">{csrf}\
         <p><label>{title_label}<br><input id=\"field-title\" name=\"title\" size=\"50\" required value=\"{title}\"></label>{title_err}</p>\
         <p><label>{parent_label} <select id=\"field-parent_id\" name=\"parent_id\">{parent_opts}</select></label>{parent_err}</p>\
         <p><label>{body_label}<br><textarea name=\"body\" rows=\"14\" cols=\"80\">{body}</textarea></label></p>\
         <p><label>{comment_label} <input name=\"comment\" size=\"40\" value=\"{comment}\"></label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{save_label}</button></p></form>",
        action = action,
        csrf = csrf_field(&ctx.csrf),
        title_label = i18n::t(lang, "wiki.form.title"),
        title = esc(&values.title),
        title_err = field_error(errors, "title"),
        parent_label = i18n::t(lang, "wiki.form.parent"),
        parent_opts = parent_options(lang, pages, values.parent_id, exclude_id),
        parent_err = field_error(errors, "parent_id"),
        body_label = i18n::t(lang, "wiki.form.body"),
        body = esc(&values.body),
        comment_label = i18n::t(lang, "wiki.form.comment"),
        comment = esc(&values.comment),
        save_label = i18n::t(lang, "common.save")
    )
}

pub async fn wiki_new_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let pages = {
        let conn = state.db.lock().unwrap();
        db::list_wiki_pages(&conn, ctx.project.id).unwrap_or_default()
    };
    // ?title= prefill serves the "create missing page" flow.
    let prefill = req.query_get("title").unwrap_or("").to_string();
    let values = WikiFormValues {
        title: prefill,
        body: String::new(),
        parent_id: None,
        comment: String::new(),
    };
    let sidebar = crate::web::project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "wiki");
    render_wiki_new(&ctx, &sidebar, &pages, &values, &[], 200)
}

/// The create form page, shared by the fresh page and the
/// validation failure re-render.
fn render_wiki_new(
    ctx: &Ctx,
    sidebar: &str,
    pages: &[WikiPage],
    values: &WikiFormValues,
    errors: &[FormError],
    status: u16,
) -> Response {
    let lang = &ctx.user.locale;
    let crumbs = wiki_crumbs(
        ctx,
        vec![(
            i18n::t(lang, "wiki.new_page_title"),
            format!("/{}/wiki/new", ctx.project.key),
        )],
    );
    let body = format!(
        "{}<h1>{}</h1>{}{}",
        crumbs,
        i18n::t(lang, "wiki.new_heading"),
        error_summary(lang, errors),
        page_form(
            ctx,
            pages,
            None,
            values,
            errors,
            &format!("/{}/wiki", ctx.project.key),
        )
    );
    let title = i18n::t(lang, "wiki.new_page_title");
    let mut resp = web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar.to_string());
    resp.status = status;
    resp
}

struct PageFields {
    title: String,
    parent_id: Option<i64>,
    body: String,
    comment: String,
}

/// Validate the page fields, collecting every error with the
/// same contract as the issue form. The parent checks only run
/// when the parent reference itself parses, and the duplicate
/// title check only when the title is otherwise valid.
fn parse_page_fields(
    state: &AppState,
    ctx: &Ctx,
    form: &HashMap<String, String>,
    self_id: Option<i64>,
) -> Result<PageFields, Vec<FormError>> {
    let lang = &ctx.user.locale;
    let mut errors: Vec<FormError> = Vec::new();
    let title = match valid_title(&field(form, "title"), lang) {
        Ok(t) => Some(t),
        Err(msg) => {
            errors.push(FormError::field("title", msg));
            None
        }
    };
    let parent_raw = field(form, "parent_id");
    let parent_parsed: Option<Option<i64>> = if parent_raw.trim().is_empty() {
        Some(None)
    } else {
        match parent_raw.trim().parse::<i64>() {
            Ok(id) => Some(Some(id)),
            Err(_) => {
                errors.push(FormError::field(
                    "parent_id",
                    i18n::t(lang, "wiki.error.parent_invalid"),
                ));
                None
            }
        }
    };
    let conn = state.db.lock().unwrap();
    let parent_id = match parent_parsed {
        Some(want) => match check_parent(&conn, ctx.project.id, want, self_id, lang) {
            Ok(p) => p,
            Err(msg) => {
                errors.push(FormError::field("parent_id", msg));
                None
            }
        },
        None => None,
    };
    // Title uniqueness within the project (excluding self).
    if let Some(title) = &title {
        if let Ok(Some(existing)) = db::wiki_page_by_title(&conn, ctx.project.id, title) {
            if Some(existing.id) != self_id {
                errors.push(FormError::field(
                    "title",
                    i18n::t(lang, "wiki.error.title_duplicate"),
                ));
            }
        }
    }
    drop(conn);
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(PageFields {
        title: title.unwrap_or_default(),
        parent_id,
        body: field(form, "body"),
        comment: field(form, "comment").trim().to_string(),
    })
}

pub async fn wiki_create_submit(state: AppState, req: Request) -> Response {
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
    let fields = match parse_page_fields(&state, &ctx, &form, None) {
        Ok(f) => f,
        Err(errors) => {
            let pages = {
                let conn = state.db.lock().unwrap();
                db::list_wiki_pages(&conn, ctx.project.id).unwrap_or_default()
            };
            let values = WikiFormValues::from_form(&form);
            let sidebar = crate::web::project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "wiki");
            return render_wiki_new(&ctx, &sidebar, &pages, &values, &errors, 400);
        }
    };
    let created = {
        let conn = state.db.lock().unwrap();
        db::create_wiki_page(
            &conn,
            ctx.project.id,
            &fields.title,
            fields.parent_id,
            &fields.body,
            ctx.user.id,
            &fields.comment,
        )
    };
    match created {
        Ok(_) => web::redirect(&page_url(&ctx.project.key, &fields.title)),
        Err(_) => {
            let msg = i18n::t(&ctx.user.locale, "wiki.error.create_failed");
            err_page(&ctx.user, &ctx.csrf, 500, &msg)
        }
    }
}

pub async fn wiki_edit_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = ensure_not_deleted(&state, &ctx, &page) {
        return r;
    }
    let (pages, body) = {
        let conn = state.db.lock().unwrap();
        (
            db::list_wiki_pages(&conn, ctx.project.id).unwrap_or_default(),
            db::wiki_current_body(&conn, page.id).unwrap_or_default().unwrap_or_default(),
        )
    };
    let values = WikiFormValues {
        title: page.title.clone(),
        body,
        parent_id: page.parent_id,
        comment: String::new(),
    };
    let sidebar = crate::web::project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "wiki");
    render_wiki_edit(&ctx, &sidebar, &pages, &page, &values, &[], 200)
}

/// The edit form page, shared by the fresh page and the
/// validation failure re-render.
fn render_wiki_edit(
    ctx: &Ctx,
    sidebar: &str,
    pages: &[WikiPage],
    page: &WikiPage,
    values: &WikiFormValues,
    errors: &[FormError],
    status: u16,
) -> Response {
    let lang = &ctx.user.locale;
    let crumbs = wiki_crumbs(
        ctx,
        vec![
            (page.title.clone(), page_url(&ctx.project.key, &page.title)),
            (
                i18n::t(lang, "wiki.edit_page_title"),
                format!("{}/edit", page_url(&ctx.project.key, &page.title)),
            ),
        ],
    );
    let action = format!(
        "/{}/wiki/{}/update",
        ctx.project.key,
        url_encode(&page.title, false)
    );
    let body_html = format!(
        "{}<h1>{}</h1>{}{}",
        crumbs,
        i18n::tf(lang, "wiki.edit_heading", &[("title", &esc(&page.title))]),
        error_summary(lang, errors),
        page_form(ctx, pages, Some(page.id), values, errors, &action)
    );
    let title = i18n::t(lang, "wiki.edit_page_title");
    let mut resp = web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body_html, sidebar.to_string());
    resp.status = status;
    resp
}

pub async fn wiki_update_submit(state: AppState, req: Request) -> Response {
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
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = ensure_not_deleted(&state, &ctx, &page) {
        return r;
    }
    let fields = match parse_page_fields(&state, &ctx, &form, Some(page.id)) {
        Ok(f) => f,
        Err(errors) => {
            let pages = {
                let conn = state.db.lock().unwrap();
                db::list_wiki_pages(&conn, ctx.project.id).unwrap_or_default()
            };
            let values = WikiFormValues::from_form(&form);
            let sidebar = crate::web::project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "wiki");
            return render_wiki_edit(&ctx, &sidebar, &pages, &page, &values, &errors, 400);
        }
    };
    let result = {
        let conn = state.db.lock().unwrap();
        db::update_wiki_page(
            &conn,
            page.id,
            &fields.title,
            fields.parent_id,
            &fields.body,
            ctx.user.id,
            &fields.comment,
        )
    };
    match result {
        Ok(_) => web::redirect(&page_url(&ctx.project.key, &fields.title)),
        Err(_) => {
            let msg = i18n::t(&ctx.user.locale, "wiki.error.update_failed");
            err_page(&ctx.user, &ctx.csrf, 500, &msg)
        }
    }
}

// ---------- view ----------

fn toc_html(lang: &str, body: &str) -> String {
    let headings = markdown::heading_list(body);
    if headings.len() < 2 {
        return String::new();
    }
    let mut out = format!("<nav><strong>{}</strong><ul>", i18n::t(lang, "wiki.toc"));
    for (idx, (level, text)) in headings.iter().enumerate() {
        out.push_str(&format!(
            "<li style=\"margin-left:{}em\"><a href=\"#h-{}\">{}</a></li>",
            (*level as i64 - 1) * 1,
            idx + 1,
            esc(text)
        ));
    }
    out.push_str("</ul></nav>");
    out
}

fn attachments_html(
    state: &AppState,
    ctx: &Ctx,
    page: &WikiPage,
    attachments: &[WikiAttachment],
) -> String {
    let _ = state; // kept for symmetry with other section builders
    let lang = &ctx.user.locale;
    let mut out = format!("<h2>{}</h2>", i18n::t(lang, "wiki.attachments"));
    if attachments.is_empty() {
        out.push_str(&format!("<p>{}</p>", i18n::t(lang, "wiki.no_attachments")));
    } else {
        out.push_str("<ul>");
        for a in attachments {
            let url = format!(
                "/{}/wiki/{}/attachments/{}",
                ctx.project.key,
                url_encode(&page.title, false),
                a.id
            );
            let conn = state.db.lock().unwrap();
            let uploader = user_label(&conn, a.uploaded_by);
            drop(conn);
            let manage = if a.uploaded_by == ctx.user.id || ctx.role == "admin" {
                format!(
                    " <form method=\"post\" action=\"/{key}/wiki/{title}/attachments/{aid}/delete\" class=\"inline-form\">{csrf}\
                     <button type=\"submit\">{delete}</button></form>",
                    key = esc(&ctx.project.key),
                    title = url_encode(&page.title, false),
                    aid = a.id,
                    csrf = csrf_field(&ctx.csrf),
                    delete = i18n::t(lang, "common.delete")
                )
            } else {
                String::new()
            };
            let meta = i18n::tf(
                lang,
                "wiki.attachment_meta",
                &[
                    ("size", &a.size.to_string()),
                    ("uploader", &esc(&uploader)),
                ],
            );
            out.push_str(&format!(
                "<li><a href=\"{url}\">{name}</a>{meta}{manage}",
                url = url,
                name = esc(&a.orig_name),
                meta = meta,
                manage = manage
            ));
            if a.content_type.starts_with("image/") {
                out.push_str(&format!("<br><img src=\"{}\" alt=\"{}\">", url, esc(&a.orig_name)));
            }
            out.push_str("</li>");
        }
        out.push_str("</ul>");
    }
    if can_write(&ctx.role) {
        out.push_str(&format!(
            "<form method=\"post\" enctype=\"multipart/form-data\" action=\"/{key}/wiki/{title}/attachments\">{csrf}\
             <p><input type=\"file\" name=\"file\" required> \
             <button type=\"submit\">{upload}</button>{limit}</p></form>",
            key = esc(&ctx.project.key),
            title = url_encode(&page.title, false),
            csrf = csrf_field(&ctx.csrf),
            upload = i18n::t(lang, "wiki.upload"),
            limit = i18n::t(lang, "wiki.upload_limit")
        ));
        out.push_str(&format!("<p>{}</p>", i18n::t(lang, "wiki.embed_hint")));
    }
    out
}

pub async fn wiki_view_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let title = req.param("title").unwrap_or("").to_string();
    let page = {
        let conn = state.db.lock().unwrap();
        db::wiki_page_by_title(&conn, ctx.project.id, &title).ok().flatten()
    };
    let lang = &ctx.user.locale;
    let page = match page {
        Some(p) => p,
        None => {
            let create = if can_write(&ctx.role) {
                format!(
                    "<p><a href=\"/{}/wiki/new?title={}\">{}</a></p>",
                    esc(&ctx.project.key),
                    url_encode(&title, false),
                    i18n::t(lang, "wiki.create_with_title")
                )
            } else {
                String::new()
            };
            let crumbs = wiki_crumbs(
                &ctx,
                vec![(title.clone(), page_url(&ctx.project.key, &title))],
            );
            let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "wiki");
            let body = format!(
                "{}<h1>Wiki：{}</h1><p>{}</p>{}",
                crumbs,
                esc(&title),
                i18n::t(lang, "wiki.not_found_body"),
                create
            );
            let mut resp = web::page_project("Wiki", Some(&ctx.user), &ctx.csrf, &body, sidebar);
            resp.status = 404;
            return resp;
        }
    };
    // Deleted pages render a tombstone notice instead of the body:
    // who deleted it and when, the (still readable) history, and a
    // restore action for writers. The version rows are untouched.
    let deletion = {
        let conn = state.db.lock().unwrap();
        db::wiki_deletion(&conn, page.id)
            .ok()
            .flatten()
            .map(|(uid, at)| (user_label(&conn, uid), at))
    };
    if let Some((by_label, at)) = deletion {
        let notice = i18n::tf(
            lang,
            "wiki.deleted_notice",
            &[("user", &esc(&by_label)), ("date", &fmt_ts(at))],
        );
        let restore = if can_write(&ctx.role) {
            format!(
                "<form method=\"post\" action=\"{url}/restore\">{csrf}\
                 <p><button type=\"submit\">{restore}</button></p></form>",
                url = page_url(&ctx.project.key, &page.title),
                csrf = csrf_field(&ctx.csrf),
                restore = i18n::t(lang, "wiki.restore")
            )
        } else {
            String::new()
        };
        let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "wiki");
        let body = format!(
            "{crumbs}<h1><a href=\"/{key}/wiki\">Wiki</a>：{title}</h1><p>{notice}</p>{restore}\
             <p><a href=\"{url}/history\">{history}</a></p>",
            crumbs = wiki_crumbs(
                &ctx,
                vec![(page.title.clone(), page_url(&ctx.project.key, &page.title))],
            ),
            key = esc(&ctx.project.key),
            title = esc(&page.title),
            notice = notice,
            restore = restore,
            url = page_url(&ctx.project.key, &page.title),
            history = i18n::t(lang, "wiki.history")
        );
        let mut resp = web::page_project(&page.title.clone(), Some(&ctx.user), &ctx.csrf, &body, sidebar);
        resp.status = 410;
        return resp;
    }
    let conn = state.db.lock().unwrap();
    let body_md = db::wiki_current_body(&conn, page.id)
        .ok()
        .flatten()
        .unwrap_or_default();
    let versions = db::list_wiki_versions(&conn, page.id).unwrap_or_default();
    let latest = versions.first();
    let latest_meta = match latest {
        Some(v) => i18n::tf(
            lang,
            "wiki.version_meta",
            &[
                ("version", &v.version.to_string()),
                ("author", &esc(&user_label(&conn, v.author_id))),
                ("date", &fmt_ts(v.created_at)),
            ],
        ),
        None => String::new(),
    };
    let attachments = db::list_wiki_attachments(&conn, page.id).unwrap_or_default();
    let lctx = build_link_ctx(&conn, &ctx, Some(&page));
    drop(conn);

    let actions = if can_write(&ctx.role) {
        format!(
            "<p><a href=\"{url}/edit\">{edit}</a> · <a href=\"{url}/history\">{history}</a></p>\
             <form method=\"post\" action=\"{url}/delete\">{csrf}\
             <p><button type=\"submit\" class=\"btn-danger\">{delete}</button></p></form>",
            url = page_url(&ctx.project.key, &page.title),
            edit = i18n::t(lang, "common.edit"),
            history = i18n::t(lang, "wiki.history"),
            csrf = csrf_field(&ctx.csrf),
            delete = i18n::t(lang, "wiki.delete")
        )
    } else {
        format!(
            "<p><a href=\"{url}/history\">{history}</a></p>",
            url = page_url(&ctx.project.key, &page.title),
            history = i18n::t(lang, "wiki.history")
        )
    };
    let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "wiki");
    let body = format!(
        "{crumbs}<h1><a href=\"/{key}/wiki\">Wiki</a>：{title}</h1><p>{meta}</p>{actions}{toc}{content}{attachments}",
        crumbs = wiki_crumbs(
            &ctx,
            vec![(page.title.clone(), page_url(&ctx.project.key, &page.title))],
        ),
        key = esc(&ctx.project.key),
        title = esc(&page.title),
        meta = latest_meta,
        actions = actions,
        toc = toc_html(lang, &body_md),
        content = markdown::render_markdown_page(&body_md, &lctx),
        attachments = attachments_html(&state, &ctx, &page, &attachments)
    );
    web::page_project(&page.title.clone(), Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

// ---------- history / version view / diff / rollback ----------

pub async fn wiki_history_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let conn = state.db.lock().unwrap();
    let versions = db::list_wiki_versions(&conn, page.id).unwrap_or_default();
    let base = page_url(&ctx.project.key, &page.title);
    let mut rows = String::new();
    for v in &versions {
        let diff_link = if v.version > 1 {
            format!(
                " · <a href=\"{base}/diff?from={}&to={}\">{label}</a>",
                v.version - 1,
                v.version,
                label = i18n::t(lang, "wiki.diff_prev")
            )
        } else {
            String::new()
        };
        let rollback = if can_write(&ctx.role) && v.version != page.current_version {
            format!(
                " <form method=\"post\" action=\"{base}/rollback\" class=\"inline-form\">{csrf}\
                 <input type=\"hidden\" name=\"version\" value=\"{ver}\">\
                 <button type=\"submit\">{label}</button></form>",
                base = base,
                csrf = csrf_field(&ctx.csrf),
                ver = v.version,
                label = i18n::t(lang, "wiki.rollback")
            )
        } else {
            String::new()
        };
        rows.push_str(&format!(
            "<tr><td><a href=\"{base}/v/{ver}\">{ver_label}</a></td><td>{author}</td><td>{ts}</td><td>{comment}</td><td>{diff}{rollback}</td></tr>",
            base = base,
            ver = v.version,
            ver_label = i18n::tf(lang, "wiki.version_label", &[("version", &v.version.to_string())]),
            author = esc(&user_label(&conn, v.author_id)),
            ts = fmt_ts(v.created_at),
            comment = esc(&v.comment),
            diff = diff_link,
            rollback = rollback
        ));
    }
    drop(conn);
    let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "wiki");
    let body = format!(
        "{crumbs}<h1>{heading}</h1>\
         <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{col_version}</th><th>{col_editor}</th><th>{col_date}</th><th>{col_comment}</th><th></th></tr>{rows}</table></div>",
        crumbs = wiki_crumbs(
            &ctx,
            vec![
                (page.title.clone(), page_url(&ctx.project.key, &page.title)),
                (
                    i18n::t(lang, "wiki.history"),
                    format!("{}/history", page_url(&ctx.project.key, &page.title)),
                ),
            ],
        ),
        heading = i18n::tf(
            lang,
            "wiki.history_heading",
            &[("title", &format!("<a href=\"{base}\">{}</a>", esc(&page.title)))]
        ),
        col_version = i18n::t(lang, "wiki.col.version"),
        col_editor = i18n::t(lang, "wiki.col.editor"),
        col_date = i18n::t(lang, "commits.col.date"),
        col_comment = i18n::t(lang, "common.comment"),
        rows = rows,
    );
    let title = i18n::t(lang, "wiki.history_page_title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

pub async fn wiki_version_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let version: i64 = req
        .param("version")
        .unwrap_or("")
        .parse()
        .unwrap_or(-1);
    let conn = state.db.lock().unwrap();
    let ver = db::wiki_version(&conn, page.id, version).ok().flatten();
    let ver = match ver {
        Some(v) => v,
        None => return web::not_found(),
    };
    let lctx = build_link_ctx(&conn, &ctx, Some(&page));
    drop(conn);
    let lang = &ctx.user.locale;
    let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "wiki");
    let body = format!(
        "{crumbs}<h1><a href=\"{base}\">{title}</a>{suffix}</h1>\
         <p class=\"warn\">{note}</p>{content}",
        crumbs = wiki_crumbs(
            &ctx,
            vec![
                (page.title.clone(), page_url(&ctx.project.key, &page.title)),
                (
                    i18n::tf(
                        lang,
                        "wiki.version_label",
                        &[("version", &ver.version.to_string())]
                    ),
                    format!("{}/v/{}", page_url(&ctx.project.key, &page.title), ver.version),
                ),
            ],
        ),
        base = page_url(&ctx.project.key, &page.title),
        title = esc(&page.title),
        suffix = i18n::tf(lang, "wiki.version_suffix", &[("version", &ver.version.to_string())]),
        note = i18n::tf(
            lang,
            "wiki.old_version_note",
            &[("current", &page.current_version.to_string())]
        ),
        content = markdown::render_markdown_page(&ver.body, &lctx),
    );
    web::page_project(&page.title.clone(), Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

/// Line-based diff (LCS) between two texts, rendered like the commit
/// diff view. Falls back to remove-all/add-all for very large inputs.
fn diff_html(old: &str, new: &str) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let mut out = String::from("<pre>");
    if a.len() * b.len() > 4_000_000 {
        for l in &a {
            out.push_str(&format!("<span class=\"del\">- {}</span>\n", esc(l)));
        }
        for l in &b {
            out.push_str(&format!("<span class=\"add\">+ {}</span>\n", esc(l)));
        }
        out.push_str("</pre>");
        return out;
    }
    let (n, m) = (a.len(), b.len());
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push_str(&format!("  {}\n", esc(a[i])));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push_str(&format!("<span class=\"del\">- {}</span>\n", esc(a[i])));
            i += 1;
        } else {
            out.push_str(&format!("<span class=\"add\">+ {}</span>\n", esc(b[j])));
            j += 1;
        }
    }
    while i < n {
        out.push_str(&format!("<span class=\"del\">- {}</span>\n", esc(a[i])));
        i += 1;
    }
    while j < m {
        out.push_str(&format!("<span class=\"add\">+ {}</span>\n", esc(b[j])));
        j += 1;
    }
    out.push_str("</pre>");
    out
}

pub async fn wiki_diff_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let to: i64 = req
        .query_get("to")
        .and_then(|v| v.parse().ok())
        .unwrap_or(page.current_version);
    let from: i64 = req
        .query_get("from")
        .and_then(|v| v.parse().ok())
        .unwrap_or(to - 1);
    let conn = state.db.lock().unwrap();
    let old = db::wiki_version(&conn, page.id, from).ok().flatten();
    let new = db::wiki_version(&conn, page.id, to).ok().flatten();
    drop(conn);
    let (old, new) = match (old, new) {
        (Some(o), Some(n)) => (o, n),
        _ => return web::not_found(),
    };
    let lang = &ctx.user.locale;
    let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "wiki");
    let body = format!(
        "{crumbs}<h1>{heading}</h1>{diff}",
        crumbs = wiki_crumbs(
            &ctx,
            vec![
                (page.title.clone(), page_url(&ctx.project.key, &page.title)),
                (
                    i18n::t(lang, "wiki.diff_page_title"),
                    format!(
                        "{}/diff?from={}&to={}",
                        page_url(&ctx.project.key, &page.title),
                        from,
                        to
                    ),
                ),
            ],
        ),
        heading = i18n::tf(
            lang,
            "wiki.diff_heading",
            &[
                ("title", &format!("<a href=\"{}\">{}</a>", page_url(&ctx.project.key, &page.title), esc(&page.title))),
                ("from", &from.to_string()),
                ("to", &to.to_string()),
            ],
        ),
        diff = diff_html(&old.body, &new.body),
    );
    let title = i18n::t(lang, "wiki.diff_page_title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

pub async fn wiki_rollback_submit(state: AppState, req: Request) -> Response {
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
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = ensure_not_deleted(&state, &ctx, &page) {
        return r;
    }
    let version: i64 = field(&form, "version").parse().unwrap_or(-1);
    let result = {
        let conn = state.db.lock().unwrap();
        match db::wiki_version(&conn, page.id, version).ok().flatten() {
            Some(target) => db::update_wiki_page(
                &conn,
                page.id,
                &page.title,
                page.parent_id,
                &target.body,
                ctx.user.id,
                &format!("版{}へ巻き戻し", version),
            )
            .map(|_| ()),
            None => Err(db::Error::msg("wiki version not found")),
        }
    };
    match result {
        Ok(()) => web::redirect(&page_url(&ctx.project.key, &page.title)),
        Err(_) => {
            let msg = i18n::t(&ctx.user.locale, "wiki.error.rollback_failed");
            err_page(&ctx.user, &ctx.csrf, 400, &msg)
        }
    }
}

// ---------- attachments ----------

struct Part {
    name: String,
    filename: Option<String>,
    data: Vec<u8>,
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || from > haystack.len() - needle.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Minimal multipart/form-data parser: text fields plus one file part
/// are all the upload form needs.
fn parse_multipart(body: &[u8], content_type: &str) -> Option<Vec<Part>> {
    let boundary = content_type.split(';').find_map(|seg| {
        let seg = seg.trim();
        seg.strip_prefix("boundary=")
            .map(|b| b.trim().trim_matches('"').to_string())
    })?;
    if boundary.is_empty() {
        return None;
    }
    let delim = format!("--{boundary}").into_bytes();
    let mut needle = Vec::with_capacity(delim.len() + 2);
    needle.extend_from_slice(b"\r\n");
    needle.extend_from_slice(&delim);
    let mut pos = find_subslice(body, &delim, 0)?;
    let mut parts = Vec::new();
    loop {
        let after = pos + delim.len();
        if body.get(after..after + 2) == Some(b"--") {
            break; // closing delimiter
        }
        if body.get(after..after + 2) != Some(b"\r\n") {
            return None;
        }
        let hdr_start = after + 2;
        let hdr_end = find_subslice(body, b"\r\n\r\n", hdr_start)?;
        let headers = String::from_utf8_lossy(&body[hdr_start..hdr_end]).to_string();
        let data_start = hdr_end + 4;
        let data_end = find_subslice(body, &needle, data_start)?;
        let mut name = String::new();
        let mut filename = None;
        for line in headers.lines() {
            if line.to_ascii_lowercase().starts_with("content-disposition:") {
                for seg in line.split(';') {
                    let seg = seg.trim();
                    if let Some(v) = seg.strip_prefix("name=\"") {
                        name = v.trim_end_matches('"').to_string();
                    } else if let Some(v) = seg.strip_prefix("filename=\"") {
                        filename = Some(v.trim_end_matches('"').to_string());
                    }
                }
            }
        }
        parts.push(Part {
            name,
            filename,
            data: body[data_start..data_end].to_vec(),
        });
        pos = data_end + 2;
    }
    Some(parts)
}

fn sanitize_filename(orig: &str) -> String {
    let base = orig.rsplit(['/', '\\']).next().unwrap_or("file");
    let mut out: String = base
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.chars().all(|c| c == '.') {
        out = "file".to_string();
    }
    out.chars().take(100).collect()
}

fn guess_content_type(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".bmp") {
        "image/bmp"
    } else if lower.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        // Anything else (including .svg and .pdf) is served as a plain
        // download to keep script-bearing formats out of the origin.
        "application/octet-stream"
    }
}

fn attachment_path(state: &AppState, page_id: i64, filename: &str) -> PathBuf {
    state
        .config
        .attachments_dir
        .join(page_id.to_string())
        .join(filename)
}

pub async fn upload_attachment_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = ensure_not_deleted(&state, &ctx, &page) {
        return r;
    }
    let lang = &ctx.user.locale;
    let content_type = req.headers.get("content-type").unwrap_or("").to_string();
    let parts = match parse_multipart(req.body(), &content_type) {
        Some(p) => p,
        None => {
            let msg = i18n::t(lang, "wiki.error.upload_bad_format");
            return err_page(&ctx.user, &ctx.csrf, 400, &msg);
        }
    };
    let csrf_ok = parts
        .iter()
        .find(|p| p.name == "csrf_token")
        .map(|p| futsunushi::csrf_valid(&req.headers, &String::from_utf8_lossy(&p.data)))
        .unwrap_or(false);
    if !csrf_ok {
        return web::forbidden();
    }
    let file = parts.iter().find(|p| p.name == "file" && p.filename.is_some());
    let file = match file {
        Some(f) if !f.data.is_empty() => f,
        _ => {
            let msg = i18n::t(lang, "wiki.error.upload_no_file");
            return err_page(&ctx.user, &ctx.csrf, 400, &msg);
        }
    };
    if file.data.len() > MAX_UPLOAD_BYTES {
        let msg = i18n::t(lang, "wiki.error.upload_too_large");
        return err_page(&ctx.user, &ctx.csrf, 413, &msg);
    }
    let orig_name = file.filename.clone().unwrap_or_default();
    let stored = format!(
        "{}_{}",
        &futsunushi::random_token()[..16],
        sanitize_filename(&orig_name)
    );
    let dir = state.config.attachments_dir.join(page.id.to_string());
    if std::fs::create_dir_all(&dir).is_err() {
        let msg = i18n::t(lang, "wiki.error.upload_dir_failed");
        return err_page(&ctx.user, &ctx.csrf, 500, &msg);
    }
    let path = dir.join(&stored);
    if std::fs::write(&path, &file.data).is_err() {
        let msg = i18n::t(lang, "wiki.error.upload_save_failed");
        return err_page(&ctx.user, &ctx.csrf, 500, &msg);
    }
    let ctype = guess_content_type(&orig_name);
    let saved = {
        let conn = state.db.lock().unwrap();
        db::add_wiki_attachment(
            &conn,
            page.id,
            &stored,
            &orig_name,
            ctype,
            file.data.len() as i64,
            ctx.user.id,
        )
    };
    match saved {
        Ok(_) => web::redirect(&page_url(&ctx.project.key, &page.title)),
        Err(_) => {
            let _ = std::fs::remove_file(&path);
            let msg = i18n::t(lang, "wiki.error.attachment_register_failed");
            err_page(&ctx.user, &ctx.csrf, 500, &msg)
        }
    }
}

pub async fn serve_attachment(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = ensure_not_deleted(&state, &ctx, &page) {
        return r;
    }
    let aid: i64 = req.param("aid").unwrap_or("").parse().unwrap_or(-1);
    let att = {
        let conn = state.db.lock().unwrap();
        db::wiki_attachment_by_id(&conn, aid).ok().flatten()
    };
    let att = match att {
        Some(a) if a.page_id == page.id => a,
        _ => return web::not_found(),
    };
    let path = attachment_path(&state, page.id, &att.filename);
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(_) => return web::not_found(),
    };
    let disposition = if att.content_type.starts_with("image/") {
        "inline"
    } else {
        "attachment"
    };
    Response::bytes(200, &att.content_type, data).header(
        "content-disposition",
        &format!(
            "{}; filename*=UTF-8''{}",
            disposition,
            url_encode(&att.orig_name, false)
        ),
    )
}

pub async fn delete_attachment_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = ensure_not_deleted(&state, &ctx, &page) {
        return r;
    }
    let aid: i64 = req.param("aid").unwrap_or("").parse().unwrap_or(-1);
    let att = {
        let conn = state.db.lock().unwrap();
        db::wiki_attachment_by_id(&conn, aid).ok().flatten()
    };
    let att = match att {
        Some(a) if a.page_id == page.id => a,
        _ => return web::not_found(),
    };
    if att.uploaded_by != ctx.user.id && ctx.role != "admin" {
        return web::forbidden();
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_wiki_attachment(&conn, att.id);
    }
    let _ = std::fs::remove_file(attachment_path(&state, page.id, &att.filename));
    web::redirect(&page_url(&ctx.project.key, &page.title))
}

// ---------- cross search ----------

pub async fn search_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let q = req.query_get("q").unwrap_or("").to_string();
    // Redmine-style jump: a query that is only digits, or `#`
    // followed by digits, names an issue by number — when such
    // an issue exists in this project, go straight to it instead
    // of showing search results. Anything else (including a
    // number with no matching issue) falls through to the
    // full-text search below, unchanged.
    {
        let trimmed = q.trim();
        let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = digits.parse::<i64>() {
                let exists = {
                    let conn = state.db.lock().unwrap();
                    db::issue_by_number(&conn, ctx.project.id, n)
                        .ok()
                        .flatten()
                        .is_some()
                };
                if exists {
                    return web::redirect(&format!(
                        "/{}/issues/{}",
                        ctx.project.key, n
                    ));
                }
            }
        }
    }
    let mut results = String::new();
    if !q.trim().is_empty() {
        let hits = {
            let conn = state.db.lock().unwrap();
            db::search_project(&conn, ctx.project.id, &q).unwrap_or_default()
        };
        if hits.is_empty() {
            results.push_str(&format!("<div class=\"blankslate\"><p>{}</p></div>", i18n::t(lang, "search.no_results")));
        }
        for h in &hits {
            let snippet = esc(&h.snippet)
                .replace('\u{1}', "<mark>")
                .replace('\u{2}', "</mark>");
            // Result kind is a text badge (the search-hit pattern in
            // GitLab), not an emoji; the snippet is de-emphasized
            // under the title link.
            match h.kind.as_str() {
                "issue" => {
                    let num = h.issue_number.unwrap_or(0);
                    results.push_str(&format!(
                        "<p class=\"result\"><span class=\"badge\">{kind}</span> <a href=\"/{key}/issues/{num}\">#{num} {title}</a><br><span class=\"result-snippet\">{snippet}</span></p>",
                        kind = i18n::t(lang, "search.kind_issue"),
                        key = esc(&ctx.project.key),
                        num = num,
                        title = esc(&h.title),
                        snippet = snippet
                    ));
                }
                "kb" => {
                    let id = h.kb_id.unwrap_or(0);
                    results.push_str(&format!(
                        "<p class=\"result\"><span class=\"badge\">{kind}</span> <a href=\"/{key}/kb/articles/{id}\">{title}</a><br><span class=\"result-snippet\">{snippet}</span></p>",
                        kind = i18n::t(lang, "search.kind_kb"),
                        key = esc(&ctx.project.key),
                        id = id,
                        title = esc(&h.title),
                        snippet = snippet
                    ));
                }
                _ => {
                    let title = h.page_title.clone().unwrap_or_else(|| h.title.clone());
                    results.push_str(&format!(
                        "<p class=\"result\"><span class=\"badge\">{kind}</span> <a href=\"{url}\">{label}</a><br><span class=\"result-snippet\">{snippet}</span></p>",
                        kind = i18n::t(lang, "search.kind_wiki"),
                        url = page_url(&ctx.project.key, &title),
                        label = i18n::tf(lang, "search.wiki_result", &[("title", &esc(&title))]),
                        snippet = snippet
                    ));
                }
            }
        }
    }
    let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "");
    let body = format!(
        "{crumbs}<h1>{heading}</h1>\
         <form method=\"get\" action=\"/{key}/search\"><p>\
         <input name=\"q\" value=\"{q}\" size=\"40\" placeholder=\"{placeholder}\" aria-label=\"{search_label}\"> \
         <button type=\"submit\">{search_label}</button></p></form>{results}",
        crumbs = crate::web::project_crumbs(
            lang,
            &ctx.project,
            vec![(
                i18n::t(lang, "search.title"),
                format!("/{}/search", ctx.project.key),
            )],
        ),
        heading = i18n::tf(lang, "search.heading", &[("project", &esc(&ctx.project.name))]),
        key = esc(&ctx.project.key),
        q = esc(&q),
        placeholder = i18n::t(lang, "project.search.placeholder"),
        search_label = i18n::t(lang, "common.search"),
        results = results
    );
    let title = i18n::t(lang, "search.title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

// ---------- page deletion / restore (soft delete) ----------
//
// Deleting a wiki page writes a tombstone (db::delete_wiki_page):
// the page and its whole version history stay in the database, the
// page disappears from listings, cross-reference contexts and
// search, and the view page shows who deleted it and when, with a
// restore action. Attachments stay on disk (they belong to the
// history). See DESIGN.md 5.4.

pub async fn wiki_delete_submit(state: AppState, req: Request) -> Response {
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
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_wiki_page(&conn, page.id, ctx.user.id);
    }
    web::redirect(&page_url(&ctx.project.key, &page.title))
}

pub async fn wiki_restore_submit(state: AppState, req: Request) -> Response {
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
    let page = match load_page(&state, &ctx, &req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::restore_wiki_page(&conn, page.id);
    }
    web::redirect(&page_url(&ctx.project.key, &page.title))
}
