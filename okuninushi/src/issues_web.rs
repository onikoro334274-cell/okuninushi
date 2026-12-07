//! Issue (ticket) web UI (DESIGN.md sections 5.2 and 8).
//!
//! List with filters, creation form, detail page with comments/change
//! history/related commits, and an edit form whose status choices are
//! restricted to the transitions the seeded workflow allows.

use kunitokotachi::{Request, Response};
use std::collections::HashMap;

use crate::futsunushi;
use crate::db::{self, Issue, IssueFilter, IssueStatus, Project, Tracker, User};
use crate::i18n;
use crate::markdown;
use crate::web::{self, csrf_field, error_summary, esc, field, field_error, fmt_ts, FormError};
use crate::AppState;

// ---------- shared helpers ----------

/// "YYYY-MM-DD" for today in the current display time zone.
/// Date-only values in the database (due dates,
/// `spent_on`) are calendar dates, so comparing them against the
/// viewer's local today is what keeps early-morning entries and
/// overdue checks on the viewer's own day.
fn today_local() -> String {
    crate::tz::today_string()
}

fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && s.chars().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

/// Empty -> Ok(None), valid date -> Ok(Some), anything else -> Err.
fn parse_date_field(
    form: &HashMap<String, String>,
    name: &str,
    lang: &str,
) -> Result<Option<String>, String> {
    let v = field(form, name);
    let v = v.trim();
    if v.is_empty() {
        Ok(None)
    } else if valid_date(v) {
        Ok(Some(v.to_string()))
    } else {
        Err(i18n::tf(lang, "issue.error.date_format", &[("value", v)]))
    }
}

fn parse_hours_field(
    form: &HashMap<String, String>,
    name: &str,
    lang: &str,
) -> Result<Option<f64>, String> {
    let v = field(form, name);
    let v = v.trim();
    if v.is_empty() {
        Ok(None)
    } else {
        match v.parse::<f64>() {
            Ok(h) if h >= 0.0 => Ok(Some(h)),
            _ => Err(i18n::tf(lang, "issue.error.hours_negative", &[("value", v)])),
        }
    }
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
/// only — the CSV export keeps the plain `user_label`.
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

/// 2.5 -> "2.5", 3.0 -> "3", 0.25 -> "0.25".
pub(crate) fn fmt_hours(h: f64) -> String {
    if h == h.trunc() {
        format!("{}", h as i64)
    } else {
        let s = format!("{h:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Link context for rendering this project's issue/wiki text.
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

fn load_issue(state: &AppState, ctx: &Ctx, req: &Request) -> Result<Issue, Response> {
    let number: i64 = req
        .param("number")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    db::issue_by_number(&conn, ctx.project.id, number)
        .ok()
        .flatten()
        .ok_or_else(web::not_found)
}

fn options_for_statuses(statuses: &[IssueStatus], current: i64) -> String {
    let mut out = String::new();
    for s in statuses {
        let sel = if s.id == current { " selected" } else { "" };
        out.push_str(&format!("<option value=\"{}\"{}>{}</option>", s.id, sel, esc(&s.name)));
    }
    out
}

fn assignee_options(
    lang: &str,
    members: &[(i64, String, String, String)],
    current: Option<i64>,
) -> String {
    let mut out = format!(
        "<option value=\"\"{}>{}</option>",
        if current.is_none() { " selected" } else { "" },
        i18n::t(lang, "common.unassigned")
    );
    for (uid, login, display, _role) in members {
        let sel = if current == Some(*uid) { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            uid,
            sel,
            esc(&web::user_label_text(display, login))
        ));
    }
    out
}

fn priority_options(lang: &str, current: i64) -> String {
    let mut out = String::new();
    for p in 1..=4 {
        let sel = if p == current { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            p,
            sel,
            i18n::priority(lang, p)
        ));
    }
    out
}

fn parent_options(
    lang: &str,
    issues: &[Issue],
    current: Option<i64>,
    exclude_id: Option<i64>,
) -> String {
    let mut out = format!(
        "<option value=\"\"{}>{}</option>",
        if current.is_none() { " selected" } else { "" },
        i18n::t(lang, "common.none")
    );
    for i in issues {
        if Some(i.id) == exclude_id {
            continue;
        }
        let sel = if current == Some(i.id) { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>#{number} {subject}</option>",
            i.id,
            sel,
            number = i.number,
            subject = esc(&i.subject)
        ));
    }
    out
}

fn ratio_options(current: i64) -> String {
    let mut out = String::new();
    for r in (0..=100).step_by(10) {
        let sel = if r == current { " selected" } else { "" };
        out.push_str(&format!("<option value=\"{}\"{}>{}%</option>", r, sel, r));
    }
    out
}

// ---------- list ----------

/// Parse repeated parameter values into ids, dropping values
/// that are not numbers and duplicates (order is preserved).
fn parse_id_list<'a>(values: impl Iterator<Item = &'a str>) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    for v in values {
        if let Ok(id) = v.parse::<i64>() {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// Visible row count of a multi-select filter control: enough
/// rows to pick from without letting a long list (project
/// members, say) dominate the filter bar.
fn multi_size(count: usize) -> usize {
    count.clamp(2, 6)
}

/// The list page's GET filter, shared by the page, the CSV
/// export and the saved-filter snapshot. Each condition accepts
/// repeated parameters (`?status=1&status=3`); a single value
/// keeps working exactly as before.
fn list_filter(req: &Request) -> IssueFilter {
    IssueFilter {
        status_ids: parse_id_list(req.query_all("status").into_iter()),
        tracker_ids: parse_id_list(req.query_all("tracker").into_iter()),
        assignee_ids: parse_id_list(req.query_all("assignee").into_iter()),
        priorities: parse_id_list(req.query_all("priority").into_iter()),
    }
}

/// The filter as a query string (only the set conditions, one
/// parameter per value), the storage format of saved filters and
/// the CSV link's suffix.
fn filter_params(filter: &IssueFilter) -> String {
    let mut parts: Vec<String> = Vec::new();
    for v in &filter.status_ids {
        parts.push(format!("status={v}"));
    }
    for v in &filter.tracker_ids {
        parts.push(format!("tracker={v}"));
    }
    for v in &filter.assignee_ids {
        parts.push(format!("assignee={v}"));
    }
    for v in &filter.priorities {
        parts.push(format!("priority={v}"));
    }
    parts.join("&")
}

pub async fn list_issues_page(state: AppState, req: Request) -> Response {
    list_issues_page_inner(&state, &req, None, 200)
}

fn list_issues_page_inner(
    state: &AppState,
    req: &Request,
    filter_error: Option<String>,
    status_code: u16,
) -> Response {
    let ctx = match load(state, req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let filter = list_filter(req);
    let (issues, trackers, statuses, members, spent_map, ms_names) = {
        let conn = state.db.lock().unwrap();
        (
            db::list_issues(&conn, ctx.project.id, &filter).unwrap_or_default(),
            db::list_trackers(&conn).unwrap_or_default(),
            db::list_statuses(&conn).unwrap_or_default(),
            db::members_with_ids(&conn, ctx.project.id).unwrap_or_default(),
            db::spent_by_issue(&conn, ctx.project.id)
                .unwrap_or_default()
                .into_iter()
                .collect::<HashMap<i64, f64>>(),
            db::issue_milestone_names(&conn, ctx.project.id).unwrap_or_default(),
        )
    };
    let tracker_name = |id: i64| {
        trackers
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.name.clone())
            .unwrap_or_default()
    };
    let status_of = |id: i64| statuses.iter().find(|s| s.id == id);
    let today = today_local();
    let conn = state.db.lock().unwrap();
    let mut rows = String::new();
    for i in &issues {
        let st = status_of(i.status_id);
        let overdue = match (&i.due_date, st) {
            (Some(d), Some(s)) => !s.is_closed && d.as_str() < today.as_str(),
            _ => false,
        };
        let due = match &i.due_date {
            Some(d) if overdue => format!(
                "<span class=\"err\">{}</span>",
                esc(&i18n::tf(lang, "issue.due_overdue", &[("date", d)]))
            ),
            Some(d) => esc(d),
            None => "－".to_string(),
        };
        rows.push_str(&format!(
            "<tr{row_class}><td><a href=\"/{key}/issues/{num}\">#{num}</a></td><td>{tracker}</td>\
             <td>{status}</td><td>{priority}</td>\
             <td class=\"subject\"><a href=\"/{key}/issues/{num}\">{subject}</a></td>\
             <td>{assignee}</td><td>{due}</td><td>{est}</td><td>{spent}</td><td>{ratio}%</td><td>{ms}</td></tr>",
            row_class = match st {
                Some(s) if s.is_closed => " class=\"closed\"",
                _ => "",
            },
            key = esc(&ctx.project.key),
            num = i.number,
            tracker = esc(&tracker_name(i.tracker_id)),
            status = st
                .map(|s| {
                    format!(
                        "<span class=\"badge {}\">{}</span>",
                        if s.is_closed { "st-closed" } else { "st-open" },
                        esc(&s.name)
                    )
                })
                .unwrap_or_default(),
            priority = format!(
                "<span class=\"badge pri-{}\">{}</span>",
                i.priority,
                i18n::priority(lang, i.priority)
            ),
            subject = esc(&i.subject),
            assignee = user_label_html(&conn, i.assignee_id),
            due = due,
            est = i
                .estimated_hours
                .map(|h| fmt_hours(h))
                .unwrap_or_else(|| "－".to_string()),
            spent = spent_map
                .get(&i.id)
                .map(|h| fmt_hours(*h))
                .unwrap_or_else(|| "0".to_string()),
            ratio = i.done_ratio,
            ms = ms_names
                .get(&i.id)
                .map(|n| esc(n))
                .unwrap_or_else(|| "－".to_string())
        ));
    }
    drop(conn);
    let mut tracker_opts = String::new();
    for t in &trackers {
        let sel = if filter.tracker_ids.contains(&t.id) { " selected" } else { "" };
        tracker_opts.push_str(&format!("<option value=\"{}\"{}>{}</option>", t.id, sel, esc(&t.name)));
    }
    let mut status_opts = String::new();
    for s in &statuses {
        let sel = if filter.status_ids.contains(&s.id) { " selected" } else { "" };
        status_opts.push_str(&format!("<option value=\"{}\"{}>{}</option>", s.id, sel, esc(&s.name)));
    }
    let mut assignee_opts = String::new();
    for (uid, login, display, _r) in &members {
        let sel = if filter.assignee_ids.contains(uid) { " selected" } else { "" };
        assignee_opts.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            uid,
            sel,
            esc(&web::user_label_text(display, login))
        ));
    }
    let mut priority_opts = String::new();
    for p in 1..=4 {
        let sel = if filter.priorities.contains(&p) { " selected" } else { "" };
        priority_opts.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            p,
            sel,
            i18n::priority(lang, p)
        ));
    }
    let new_link = if can_write(&ctx.role) {
        format!(
            "<p><a href=\"/{}/issues/new\">{}</a></p>",
            esc(&ctx.project.key),
            i18n::t(lang, "issue_list.new")
        )
    } else {
        String::new()
    };
    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![(
            i18n::t(lang, "issue_list.title"),
            format!("/{}/issues", ctx.project.key),
        )],
    );
    let sidebar = crate::web::project_sidebar(state, lang, &ctx.project, &ctx.role, "issues");
    // ----- saved filters + CSV -----
    let params = filter_params(&filter);
    let csv_href = if params.is_empty() {
        format!("/{}/issues.csv", ctx.project.key)
    } else {
        format!("/{}/issues.csv?{}", ctx.project.key, params)
    };
    let saved_filters = {
        let conn = state.db.lock().unwrap();
        db::list_saved_issue_filters(&conn, ctx.project.id, ctx.user.id)
            .unwrap_or_default()
    };
    let mut saved_html = format!("<h2>{}</h2>", i18n::t(lang, "saved_filter.title"));
    if let Some(e) = &filter_error {
        saved_html.push_str(&format!(
            "<p class=\"err\" role=\"alert\">{}</p>",
            esc(e)
        ));
    }
    if saved_filters.is_empty() {
        saved_html.push_str(&format!("<p>{}</p>", i18n::t(lang, "saved_filter.none")));
    } else {
        saved_html.push_str("<ul>");
        for f in &saved_filters {
            let href = if f.params.is_empty() {
                format!("/{}/issues", ctx.project.key)
            } else {
                format!("/{}/issues?{}", ctx.project.key, f.params)
            };
            let public_mark = if f.is_public {
                format!(" ({})", i18n::t(lang, "saved_filter.public"))
            } else {
                String::new()
            };
            let delete_form = if f.user_id == ctx.user.id {
                format!(
                    " <form method=\"post\" action=\"/{key}/issues/filters/{fid}/delete\" class=\"inline\">{csrf}<button type=\"submit\">{delete}</button></form>",
                    key = esc(&ctx.project.key),
                    fid = f.id,
                    csrf = csrf_field(&ctx.csrf),
                    delete = i18n::t(lang, "common.delete"),
                )
            } else {
                String::new()
            };
            saved_html.push_str(&format!(
                "<li><a href=\"{href}\">{name}</a>{public_mark}{delete_form}</li>",
                href = esc(&href),
                name = esc(&f.name),
                public_mark = public_mark,
                delete_form = delete_form,
            ));
        }
        saved_html.push_str("</ul>");
    }
    let mut hidden = String::new();
    for (name, values) in [
        ("status", &filter.status_ids),
        ("tracker", &filter.tracker_ids),
        ("assignee", &filter.assignee_ids),
        ("priority", &filter.priorities),
    ] {
        for v in values {
            hidden.push_str(&format!(
                "<input type=\"hidden\" name=\"{name}\" value=\"{v}\">"
            ));
        }
    }
    saved_html.push_str(&format!(
        "<form method=\"post\" action=\"/{key}/issues/filters\">{csrf}{hidden}<p>\
         <label>{name_label} <input name=\"name\" required></label> \
         <label><input type=\"checkbox\" name=\"is_public\"> {public_label}</label> \
         <button type=\"submit\">{save_label}</button></p></form>",
        key = esc(&ctx.project.key),
        csrf = csrf_field(&ctx.csrf),
        hidden = hidden,
        name_label = i18n::t(lang, "saved_filter.name"),
        public_label = i18n::t(lang, "saved_filter.public"),
        save_label = i18n::t(lang, "saved_filter.save"),
    ));
    let body = format!(
        "{crumbs}<h1>{heading}</h1>{new_link}\
         <form method=\"get\" class=\"filters\" action=\"/{key}/issues\">\
         <label>{status_label} <select name=\"status\" multiple size=\"{status_size}\">{status_opts}</select></label> \
         <label>{tracker_label} <select name=\"tracker\" multiple size=\"{tracker_size}\">{tracker_opts}</select></label> \
         <label>{assignee_label} <select name=\"assignee\" multiple size=\"{assignee_size}\">{assignee_opts}</select></label> \
         <label>{priority_label} <select name=\"priority\" multiple size=\"4\">{priority_opts}</select></label> \
         <button type=\"submit\">{filter_label}</button></form>\
         <p>{count_label} · <a href=\"{csv_href}\">{csv_label}</a> · <a href=\"/{key}/issues/triage\">{triage_label}</a></p>\
         <div class=\"tbl-wrap\"><table class=\"list\" data-kbd-list><tr><th>#</th><th>{tracker_label}</th><th>{status_label}</th><th>{priority_label}</th>\
         <th>{subject_label}</th><th>{assignee_label}</th><th>{due_label}</th><th>{est_label}</th><th>{spent_label}</th><th>{progress_label}</th><th>{milestone_label}</th></tr>{rows}</table></div>{saved}",
        heading = i18n::tf(
            lang,
            "issue_list.heading",
            &[("project", &esc(&ctx.project.name))]
        ),
        new_link = new_link,
        key = esc(&ctx.project.key),
        status_label = i18n::t(lang, "common.status"),
        status_opts = status_opts,
        status_size = multi_size(statuses.len()),
        tracker_label = i18n::t(lang, "common.tracker"),
        tracker_opts = tracker_opts,
        tracker_size = multi_size(trackers.len()),
        assignee_label = i18n::t(lang, "common.assignee"),
        assignee_opts = assignee_opts,
        assignee_size = multi_size(members.len()),
        priority_label = i18n::t(lang, "common.priority"),
        priority_opts = priority_opts,
        filter_label = i18n::t(lang, "common.filter"),
        count_label = i18n::tf(lang, "issue_list.count", &[("count", &issues.len().to_string())]),
        subject_label = i18n::t(lang, "common.subject"),
        due_label = i18n::t(lang, "common.due_date"),
        est_label = i18n::t(lang, "issue.col.estimated"),
        spent_label = i18n::t(lang, "issue.col.spent"),
        progress_label = i18n::t(lang, "common.progress"),
        milestone_label = i18n::t(lang, "milestone.title"),
        rows = rows,
        crumbs = crumbs,
        csv_href = esc(&csv_href),
        csv_label = i18n::t(lang, "issue_list.csv"),
        triage_label = i18n::t(lang, "triage.link"),
        saved = saved_html
    );
    let title = i18n::t(lang, "issue_list.title");
    let mut resp = web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar);
    resp.status = status_code;
    resp
}

// ---------- triage view ----------

/// The triage queue: issues still in the initial status with no
/// assignee, oldest first (the data comes from
/// `db::list_triage_issues`). It is a fixed entry point, not a
/// filter preset: saved filters store arbitrary conditions a user
/// chose, and the dashboard to-do list aggregates what is already
/// assigned to *you* — this view is the complement, the work
/// nobody has picked up yet. Rows open the detail page, where the
/// assignee and status are set (which removes the issue here).
pub async fn triage_issues_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let (issues, trackers, initial_name) = {
        let conn = state.db.lock().unwrap();
        let initial_name = db::default_status_id(&conn)
            .ok()
            .flatten()
            .and_then(|id| {
                db::list_statuses(&conn)
                    .ok()?
                    .into_iter()
                    .find(|s| s.id == id)
            })
            .map(|s| s.name)
            .unwrap_or_default();
        (
            db::list_triage_issues(&conn, ctx.project.id).unwrap_or_default(),
            db::list_trackers(&conn).unwrap_or_default(),
            initial_name,
        )
    };
    let tracker_name = |id: i64| {
        trackers
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.name.clone())
            .unwrap_or_default()
    };
    let conn = state.db.lock().unwrap();
    let mut rows = String::new();
    for i in &issues {
        rows.push_str(&format!(
            "<tr><td><a href=\"/{key}/issues/{num}\">#{num}</a></td><td>{tracker}</td>\
             <td>{priority}</td>\
             <td class=\"subject\"><a href=\"/{key}/issues/{num}\">{subject}</a></td>\
             <td>{author}</td><td>{created}</td></tr>",
            key = esc(&ctx.project.key),
            num = i.number,
            tracker = esc(&tracker_name(i.tracker_id)),
            priority = format!(
                "<span class=\"badge pri-{}\">{}</span>",
                i.priority,
                i18n::priority(lang, i.priority)
            ),
            subject = esc(&i.subject),
            author = user_label_html(&conn, Some(i.author_id)),
            created = fmt_ts(i.created_at),
        ));
    }
    drop(conn);
    let table = if issues.is_empty() {
        format!(
            "<div class=\"blankslate\"><p>{}</p></div>",
            i18n::t(lang, "triage.empty")
        )
    } else {
        format!(
            "<p>{}</p><div class=\"tbl-wrap\"><table class=\"list\" data-kbd-list>\
             <tr><th>#</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
            i18n::tf(lang, "issue_list.count", &[("count", &issues.len().to_string())]),
            i18n::t(lang, "common.tracker"),
            i18n::t(lang, "common.priority"),
            i18n::t(lang, "common.subject"),
            i18n::t(lang, "issue.meta.author"),
            i18n::t(lang, "issue.meta.created"),
            rows,
        )
    };
    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![
            (
                i18n::t(lang, "issue_list.title"),
                format!("/{}/issues", ctx.project.key),
            ),
            (
                i18n::t(lang, "triage.title"),
                format!("/{}/issues/triage", ctx.project.key),
            ),
        ],
    );
    let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "issues");
    let body = format!(
        "{crumbs}<h1>{heading}</h1><p>{desc}</p>{table}\
         <p><a href=\"/{key}/issues\">{back}</a></p>",
        crumbs = crumbs,
        heading = i18n::tf(
            lang,
            "triage.heading",
            &[("project", &esc(&ctx.project.name))]
        ),
        desc = i18n::tf(lang, "triage.description", &[("status", &esc(&initial_name))]),
        table = table,
        key = esc(&ctx.project.key),
        back = i18n::t(lang, "triage.back"),
    );
    let title = i18n::t(lang, "triage.title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

// ---------- CSV export ----------

/// The filtered issue list as CSV (DESIGN.md 5.2): the list
/// page's columns plus author and timestamps, UTF-8 with a BOM
/// and CRLF endings like the timesheet CSV export. Access
/// is the list's own — `load` restricts the project to members.
pub async fn issues_csv(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let filter = list_filter(&req);
    let conn = state.db.lock().unwrap();
    let issues = db::list_issues(&conn, ctx.project.id, &filter).unwrap_or_default();
    let trackers = db::list_trackers(&conn).unwrap_or_default();
    let statuses = db::list_statuses(&conn).unwrap_or_default();
    let spent_map: HashMap<i64, f64> = db::spent_by_issue(&conn, ctx.project.id)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let name_of = |rows: &[Tracker], id: i64| {
        rows.iter()
            .find(|t| t.id == id)
            .map(|t| t.name.clone())
            .unwrap_or_default()
    };
    let status_name = |id: i64| {
        statuses
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.clone())
            .unwrap_or_default()
    };
    let header = csv_line(&[
        "#".to_string(),
        i18n::t(lang, "common.tracker"),
        i18n::t(lang, "common.status"),
        i18n::t(lang, "common.priority"),
        i18n::t(lang, "common.subject"),
        i18n::t(lang, "common.assignee"),
        i18n::t(lang, "issue.meta.author"),
        i18n::t(lang, "common.start_date"),
        i18n::t(lang, "common.due_date"),
        i18n::t(lang, "issue.col.estimated"),
        i18n::t(lang, "issue.col.spent"),
        i18n::t(lang, "common.progress"),
        i18n::t(lang, "issue.meta.created"),
        i18n::t(lang, "issue.meta.updated"),
    ]);
    let mut lines = vec![header];
    for i in &issues {
        lines.push(csv_line(&[
            i.number.to_string(),
            name_of(&trackers, i.tracker_id),
            status_name(i.status_id),
            i18n::priority(lang, i.priority),
            i.subject.clone(),
            user_label(&conn, i.assignee_id),
            user_label(&conn, Some(i.author_id)),
            i.start_date.clone().unwrap_or_default(),
            i.due_date.clone().unwrap_or_default(),
            i.estimated_hours.map(fmt_hours).unwrap_or_default(),
            spent_map
                .get(&i.id)
                .map(|h| fmt_hours(*h))
                .unwrap_or_else(|| "0".to_string()),
            format!("{}%", i.done_ratio),
            fmt_ts(i.created_at),
            fmt_ts(i.updated_at),
        ]));
    }
    drop(conn);
    let mut out = String::from("\u{feff}");
    out.push_str(&lines.join("\r\n"));
    out.push_str("\r\n");
    let mut resp = Response::bytes(200, "text/csv; charset=utf-8", out.into_bytes());
    resp.headers.set(
        "content-disposition",
        &format!("attachment; filename=\"{}-issues.csv\"", ctx.project.key),
    );
    resp
}

// ---------- saved filters ----------

pub async fn save_issue_filter_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let name = field(&form, "name").trim().to_string();
    if name.is_empty() {
        let msg = i18n::t(&ctx.user.locale, "saved_filter.error.name_required");
        return list_issues_page_inner(&state, &req, Some(msg), 400);
    }
    // The snapshot is rebuilt from the posted hidden fields (one
    // per selected value), so what gets stored is exactly the
    // filter the user was looking at when they pressed save.
    let filter = IssueFilter {
        status_ids: parse_id_list(req.form_all("status").iter().map(|s| s.as_str())),
        tracker_ids: parse_id_list(req.form_all("tracker").iter().map(|s| s.as_str())),
        assignee_ids: parse_id_list(req.form_all("assignee").iter().map(|s| s.as_str())),
        priorities: parse_id_list(req.form_all("priority").iter().map(|s| s.as_str())),
    };
    let params = filter_params(&filter);
    {
        let conn = state.db.lock().unwrap();
        let _ = db::create_saved_issue_filter(
            &conn,
            ctx.user.id,
            ctx.project.id,
            &name,
            form.contains_key("is_public"),
            &params,
        );
    }
    let back = if params.is_empty() {
        format!("/{}/issues", ctx.project.key)
    } else {
        format!("/{}/issues?{}", ctx.project.key, params)
    };
    web::redirect(&back)
}

pub async fn delete_issue_filter_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let fid: i64 = req.param("fid").unwrap_or_default().parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        // Only the owner may delete; a shared filter stays until
        // its owner removes it.
        if let Ok(Some(f)) = db::saved_issue_filter_by_id(&conn, fid) {
            if f.user_id == ctx.user.id && f.project_id == ctx.project.id {
                let _ = db::delete_saved_issue_filter(&conn, fid);
            }
        }
    }
    web::redirect(&format!("/{}/issues", ctx.project.key))
}

// ---------- relations ----------

/// Assign / unassign the issue's milestone. The form
/// field carries the milestone id, or an empty value to unassign.
/// The milestone must belong to the same project.
pub async fn milestone_assign_submit(state: AppState, req: Request) -> Response {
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
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let raw = field(&form, "milestone_id").trim().to_string();
    let target: Option<i64> = if raw.is_empty() {
        None
    } else {
        match raw.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => return web::not_found(),
        }
    };
    {
        let conn = state.db.lock().unwrap();
        if let Some(mid) = target {
            let belongs = db::milestone_by_id(&conn, mid)
                .ok()
                .flatten()
                .map(|m| m.project_id == ctx.project.id)
                .unwrap_or(false);
            if !belongs {
                return web::not_found();
            }
        }
        let _ = db::set_issue_milestone(&conn, issue.id, target);
    }
    web::redirect(&format!(
        "/{}/issues/{}",
        ctx.project.key, issue.number
    ))
}

pub async fn add_relation_submit(state: AppState, req: Request) -> Response {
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
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let fail = |state: &AppState, req: &Request, msg: String| {
        let mut resp = render_issue_detail(
            state,
            req,
            DetailState {
                rel_error: Some(msg),
                ..Default::default()
            },
        );
        resp.status = 400;
        resp
    };
    let other_number: i64 = field(&form, "other_number")
        .trim()
        .trim_start_matches('#')
        .parse()
        .unwrap_or(0);
    let relation_type = field(&form, "relation_type");
    if !["relates", "blocks", "duplicates"].contains(&relation_type.as_str()) {
        return fail(
            &state,
            &req,
            i18n::t(&lang, "relation.error.type_invalid"),
        );
    }
    let other = {
        let conn = state.db.lock().unwrap();
        db::issue_by_number(&conn, ctx.project.id, other_number)
            .ok()
            .flatten()
    };
    let other = match other {
        Some(o) => o,
        None => {
            return fail(
                &state,
                &req,
                i18n::t(&lang, "relation.error.not_found"),
            )
        }
    };
    if other.id == issue.id {
        return fail(&state, &req, i18n::t(&lang, "relation.error.self"));
    }
    let added = {
        let conn = state.db.lock().unwrap();
        db::add_issue_relation(&conn, issue.id, other.id, &relation_type, ctx.user.id)
    };
    match added {
        Ok(_) => web::redirect(&format!(
            "/{}/issues/{}",
            ctx.project.key, issue.number
        )),
        Err(_) => fail(
            &state,
            &req,
            i18n::t(&lang, "relation.error.duplicate"),
        ),
    }
}

pub async fn delete_relation_submit(state: AppState, req: Request) -> Response {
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
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let rid: i64 = req.param("rid").unwrap_or_default().parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        if let Ok(Some(rel)) = db::issue_relation_by_id(&conn, rid) {
            // The row must actually touch this issue (either side).
            if rel.issue_id == issue.id || rel.other_issue_id == issue.id {
                let _ = db::delete_issue_relation(&conn, rid);
            }
        }
    }
    web::redirect(&format!(
        "/{}/issues/{}",
        ctx.project.key, issue.number
    ))
}

// ---------- create ----------

/// The values an issue form renders with. On a validation failure
/// the form is re-rendered from the *submitted* values, so nothing
/// the user typed is lost; on a fresh render they come
/// from the issue being edited, or from defaults.
struct IssueFormValues {
    tracker_id: i64, // 0 = no explicit selection (browser shows the first)
    subject: String,
    description: String,
    assignee_id: Option<i64>,
    priority: i64,
    start_date: String,
    due_date: String,
    estimated_hours: String, // raw text: an invalid entry must survive the round trip
    done_ratio: i64,
    parent_issue_id: Option<i64>,
}

impl IssueFormValues {
    fn empty() -> Self {
        IssueFormValues {
            tracker_id: 0,
            subject: String::new(),
            description: String::new(),
            assignee_id: None,
            priority: 2,
            start_date: String::new(),
            due_date: String::new(),
            estimated_hours: String::new(),
            done_ratio: 0,
            parent_issue_id: None,
        }
    }

    fn from_issue(i: &Issue) -> Self {
        IssueFormValues {
            tracker_id: i.tracker_id,
            subject: i.subject.clone(),
            description: i.description.clone(),
            assignee_id: i.assignee_id,
            priority: i.priority,
            start_date: i.start_date.clone().unwrap_or_default(),
            due_date: i.due_date.clone().unwrap_or_default(),
            estimated_hours: i
                .estimated_hours
                .map(|h| h.to_string())
                .unwrap_or_default(),
            done_ratio: i.done_ratio,
            parent_issue_id: i.parent_issue_id,
        }
    }

    /// Initial values from an issue template: the
    /// template's fixed fields; its assignee applies only when
    /// they are a member of the target project. Dates, estimates
    /// and progress are per-issue and never templated.
    fn from_template(t: &db::IssueTemplate, member_ids: &[i64]) -> Self {
        IssueFormValues {
            tracker_id: t.tracker_id.unwrap_or(0),
            subject: t.subject.clone(),
            description: t.description.clone(),
            assignee_id: t.assignee_id.filter(|uid| member_ids.contains(uid)),
            priority: t.priority.unwrap_or(2),
            start_date: String::new(),
            due_date: String::new(),
            estimated_hours: String::new(),
            done_ratio: 0,
            parent_issue_id: None,
        }
    }

    /// Lenient read of a submitted form: unparseable selects fall
    /// back to "no selection" (their error is reported separately by
    /// `parse_issue_fields`); text fields keep the raw input.
    fn from_form(form: &HashMap<String, String>) -> Self {
        let parse_id = |name: &str| field(form, name).trim().parse::<i64>().ok();
        IssueFormValues {
            tracker_id: parse_id("tracker_id").unwrap_or(0),
            subject: field(form, "subject"),
            description: field(form, "description"),
            assignee_id: parse_id("assignee_id"),
            priority: parse_id("priority").unwrap_or(2),
            start_date: field(form, "start_date"),
            due_date: field(form, "due_date"),
            estimated_hours: field(form, "estimated_hours"),
            done_ratio: parse_id("done_ratio").unwrap_or(0),
            parent_issue_id: parse_id("parent_issue_id"),
        }
    }
}

fn issue_form_fields(
    lang: &str,
    trackers: &[Tracker],
    members: &[(i64, String, String, String)],
    all: &[Issue],
    values: &IssueFormValues,
    errors: &[FormError],
    editing: bool,
    self_id: Option<i64>,
) -> String {
    let tracker_opts = {
        let mut out = String::new();
        for t in trackers {
            let sel = if values.tracker_id == t.id { " selected" } else { "" };
            out.push_str(&format!("<option value=\"{}\"{}>{}</option>", t.id, sel, esc(&t.name)));
        }
        out
    };
    // The tracker is fixed after creation (it drives the workflow), so in
    // edit mode the select is disabled and the value rides a hidden field.
    let (tracker_select, tracker_hidden) = if editing {
        (
            format!("<select id=\"field-tracker_id\" disabled>{}</select>", tracker_opts),
            format!("<input type=\"hidden\" name=\"tracker_id\" value=\"{}\">", values.tracker_id),
        )
    } else {
        (
            format!("<select id=\"field-tracker_id\" name=\"tracker_id\">{}</select>", tracker_opts),
            String::new(),
        )
    };
    // Pajamas forms convention: fields are required by default and
    // optional ones carry the "(optional)" suffix on their label.
    let opt = format!(
        "<span class=\"opt\">{}</span>",
        i18n::t(lang, "common.optional")
    );
    format!(
        "<p><label>{} {}{}</label>{}</p>\
         <p><label>{}<br><input id=\"field-subject\" name=\"subject\" size=\"60\" required value=\"{}\"></label>{}</p>\
         <p><label>{} {}<br><textarea id=\"field-description\" name=\"description\" rows=\"8\" cols=\"70\">{}</textarea></label>{}</p>\
         <p><label>{} {} <select id=\"field-assignee_id\" name=\"assignee_id\">{}</select></label>{} \
         <label>{} <select id=\"field-priority\" name=\"priority\">{}</select></label>{}</p>\
         <p><label>{} {} <input type=\"date\" id=\"field-start_date\" name=\"start_date\" value=\"{}\"></label>{} \
         <label>{} {} <input type=\"date\" id=\"field-due_date\" name=\"due_date\" value=\"{}\"></label>{}</p>\
         <p><label>{} {} <input id=\"field-estimated_hours\" name=\"estimated_hours\" size=\"6\" value=\"{}\"></label>{} \
         <label>{} <select id=\"field-done_ratio\" name=\"done_ratio\">{}</select></label>{}</p>\
         <p><label>{} {} <select id=\"field-parent_issue_id\" name=\"parent_issue_id\">{}</select></label>{}</p>",
        i18n::t(lang, "common.tracker"),
        tracker_select,
        tracker_hidden,
        field_error(errors, "tracker_id"),
        i18n::t(lang, "common.subject"),
        esc(&values.subject),
        field_error(errors, "subject"),
        i18n::t(lang, "issue.description_label"),
        opt,
        esc(&values.description),
        field_error(errors, "description"),
        i18n::t(lang, "common.assignee"),
        opt,
        assignee_options(lang, members, values.assignee_id),
        field_error(errors, "assignee_id"),
        i18n::t(lang, "common.priority"),
        priority_options(lang, values.priority),
        field_error(errors, "priority"),
        i18n::t(lang, "common.start_date"),
        opt,
        esc(&values.start_date),
        field_error(errors, "start_date"),
        i18n::t(lang, "common.due_date"),
        opt,
        esc(&values.due_date),
        field_error(errors, "due_date"),
        i18n::t(lang, "issue.est_hours_label"),
        opt,
        esc(&values.estimated_hours),
        field_error(errors, "estimated_hours"),
        i18n::t(lang, "common.progress"),
        ratio_options(values.done_ratio),
        field_error(errors, "done_ratio"),
        i18n::t(lang, "issue.parent_label"),
        opt,
        parent_options(lang, all, values.parent_issue_id, self_id),
        field_error(errors, "parent_issue_id")
    )
}

pub async fn new_issue_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    // Initial values, in priority order: an explicit
    // copy source, an explicitly chosen template, or the default
    // template of the chosen (or first) tracker.
    let parse_q = |name: &str| {
        req.query_get(name)
            .and_then(|v| v.trim().parse::<i64>().ok())
    };
    let mut values = IssueFormValues::empty();
    let mut copy_from: Option<i64> = None;
    let mut applied_template: Option<i64> = None;
    {
        let conn = state.db.lock().unwrap();
        let members = db::members_with_ids(&conn, ctx.project.id).unwrap_or_default();
        let member_ids: Vec<i64> = members.iter().map(|(id, ..)| *id).collect();
        if let Some(num) = parse_q("copy_from") {
            if let Ok(Some(src)) = db::issue_by_number(&conn, ctx.project.id, num) {
                values = IssueFormValues::from_issue(&src);
                // A copy starts unparented, at the default status
                // (the create path always uses it) and without
                // history, comments, time entries or watchers;
                // the link back is kept as a copied_from relation.
                values.parent_issue_id = None;
                copy_from = Some(src.id);
            }
        } else if let Some(tid) = parse_q("template") {
            if let Ok(Some(t)) = db::issue_template_by_id(&conn, tid) {
                if t.project_id.is_none() || t.project_id == Some(ctx.project.id) {
                    values = IssueFormValues::from_template(&t, &member_ids);
                    applied_template = Some(t.id);
                    if values.tracker_id == 0 {
                        if let Some(tq) = parse_q("tracker") {
                            values.tracker_id = tq;
                        }
                    }
                }
            }
        } else {
            let trackers = db::list_trackers(&conn).unwrap_or_default();
            let tracker = parse_q("tracker").or_else(|| trackers.first().map(|t| t.id));
            if let Some(tracker) = tracker {
                values.tracker_id = tracker;
                if let Ok(Some(t)) =
                    db::default_issue_template(&conn, ctx.project.id, tracker)
                {
                    let mut v = IssueFormValues::from_template(&t, &member_ids);
                    v.tracker_id = tracker;
                    values = v;
                    applied_template = Some(t.id);
                }
            }
        }
    }
    let picker = template_picker_html(&state, &ctx, &values, applied_template);
    render_new_issue_page(&state, &ctx, &values, &[], 200, &picker, copy_from)
}

/// The template picker above the create form: a GET
/// form, so picking a tracker/template re-renders the create page
/// with the template's values in place (the survey's GET
/// re-render approach). Applying replaces the current field
/// values, which the note under the form says out loud.
fn template_picker_html(
    state: &AppState,
    ctx: &Ctx,
    values: &IssueFormValues,
    applied_template: Option<i64>,
) -> String {
    let (trackers, templates) = {
        let conn = state.db.lock().unwrap();
        (
            db::list_trackers(&conn).unwrap_or_default(),
            db::visible_issue_templates(&conn, ctx.project.id).unwrap_or_default(),
        )
    };
    if templates.is_empty() {
        return String::new();
    }
    let lang = &ctx.user.locale;
    let current_tracker = if values.tracker_id != 0 {
        values.tracker_id
    } else {
        trackers.first().map(|t| t.id).unwrap_or(0)
    };
    let mut tracker_opts = String::new();
    for t in &trackers {
        let sel = if t.id == current_tracker { " selected" } else { "" };
        tracker_opts.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            t.id,
            sel,
            esc(&t.name)
        ));
    }
    let mut template_opts = format!(
        "<option value=\"\"{}>{}</option>",
        if applied_template.is_none() { " selected" } else { "" },
        i18n::t(lang, "template.auto")
    );
    for t in &templates {
        let sel = if applied_template == Some(t.id) {
            " selected"
        } else {
            ""
        };
        template_opts.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            t.id,
            sel,
            esc(&t.name)
        ));
    }
    format!(
        "<form method=\"get\" action=\"/{key}/issues/new\"><p>\
         <label>{tracker_label} <select name=\"tracker\">{tracker_opts}</select></label> \
         <label>{template_label} <select name=\"template\">{template_opts}</select></label> \
         <button type=\"submit\">{apply}</button></p>\
         <p>{note}</p></form>",
        key = esc(&ctx.project.key),
        tracker_label = i18n::t(lang, "common.tracker"),
        tracker_opts = tracker_opts,
        template_label = i18n::t(lang, "template.title"),
        template_opts = template_opts,
        apply = i18n::t(lang, "template.apply"),
        note = i18n::t(lang, "template.replace_note"),
    )
}

/// The create form, shared by the fresh page and the validation
/// failure re-render (submitted values restored, errors summarized
/// at the top and repeated under their fields).
fn render_new_issue_page(
    state: &AppState,
    ctx: &Ctx,
    values: &IssueFormValues,
    errors: &[FormError],
    status: u16,
    picker: &str,
    copy_from: Option<i64>,
) -> Response {
    let (trackers, members, all) = {
        let conn = state.db.lock().unwrap();
        (
            db::list_trackers(&conn).unwrap_or_default(),
            db::members_with_ids(&conn, ctx.project.id).unwrap_or_default(),
            db::all_issues(&conn, ctx.project.id).unwrap_or_default(),
        )
    };
    let lang = &ctx.user.locale;
    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![
            (
                i18n::t(lang, "issue_list.title"),
                format!("/{}/issues", ctx.project.key),
            ),
            (
                i18n::t(lang, "issue_new.title"),
                format!("/{}/issues/new", ctx.project.key),
            ),
        ],
    );
    let sidebar = crate::web::project_sidebar(state, lang, &ctx.project, &ctx.role, "issues");
    let copy_hidden = copy_from
        .map(|id| format!("<input type=\"hidden\" name=\"copy_from\" value=\"{}\">", id))
        .unwrap_or_default();
    let body = format!(
        "{}<h1>{}</h1>{}{}<form method=\"post\" class=\"vform\" action=\"/{}/issues\">{}{}{}\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        crumbs,
        i18n::t(lang, "issue_new.title"),
        error_summary(lang, errors),
        picker,
        esc(&ctx.project.key),
        csrf_field(&ctx.csrf),
        copy_hidden,
        issue_form_fields(lang, &trackers, &members, &all, values, errors, false, None),
        i18n::t(lang, "common.create")
    );
    let title = i18n::t(lang, "issue_new.title");
    let mut resp = web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar);
    resp.status = status;
    resp
}

/// Parse and validate the shared create/edit fields (except status).
struct IssueFields {
    tracker_id: i64,
    subject: String,
    description: String,
    assignee_id: Option<i64>,
    priority: i64,
    start_date: Option<String>,
    due_date: Option<String>,
    estimated_hours: Option<f64>,
    done_ratio: i64,
    parent_issue_id: Option<i64>,
}

/// Validate the shared create/edit fields, collecting *every*
/// error (each tagged with its field) instead of stopping at the
/// first one, so the re-rendered form can list them all.
fn parse_issue_fields(
    state: &AppState,
    ctx: &Ctx,
    form: &HashMap<String, String>,
    self_id: Option<i64>,
) -> Result<IssueFields, Vec<FormError>> {
    let lang = &ctx.user.locale;
    let mut errors: Vec<FormError> = Vec::new();
    let subject = field(form, "subject").trim().to_string();
    if subject.is_empty() {
        errors.push(FormError::field(
            "subject",
            i18n::t(lang, "issue.error.subject_required"),
        ));
    }
    let conn = state.db.lock().unwrap();
    let tracker_id: Option<i64> = match field(form, "tracker_id").trim().parse::<i64>() {
        Ok(id) => {
            if db::tracker_by_id(&conn, id).ok().flatten().is_none() {
                errors.push(FormError::field(
                    "tracker_id",
                    i18n::t(lang, "issue.error.tracker_missing"),
                ));
                None
            } else {
                Some(id)
            }
        }
        Err(_) => {
            errors.push(FormError::field(
                "tracker_id",
                i18n::t(lang, "issue.error.tracker_invalid"),
            ));
            None
        }
    };
    let assignee_raw = field(form, "assignee_id");
    let assignee_id: Option<i64> = if assignee_raw.trim().is_empty() {
        None
    } else {
        match assignee_raw.trim().parse::<i64>() {
            Ok(uid) => {
                let members = db::members_with_ids(&conn, ctx.project.id).unwrap_or_default();
                if members.iter().any(|(id, ..)| *id == uid) {
                    Some(uid)
                } else {
                    errors.push(FormError::field(
                        "assignee_id",
                        i18n::t(lang, "issue.error.assignee_not_member"),
                    ));
                    None
                }
            }
            Err(_) => {
                errors.push(FormError::field(
                    "assignee_id",
                    i18n::t(lang, "issue.error.assignee_invalid"),
                ));
                None
            }
        }
    };
    let parent_raw = field(form, "parent_issue_id");
    let parent_issue_id: Option<i64> = if parent_raw.trim().is_empty() {
        None
    } else {
        match parent_raw.trim().parse::<i64>() {
            Err(_) => {
                errors.push(FormError::field(
                    "parent_issue_id",
                    i18n::t(lang, "issue.error.parent_invalid"),
                ));
                None
            }
            Ok(pid) => {
                let parent = db::issue_by_id(&conn, pid)
                    .ok()
                    .flatten()
                    .filter(|p| p.project_id == ctx.project.id);
                match parent {
                    None => {
                        errors.push(FormError::field(
                            "parent_issue_id",
                            i18n::t(lang, "issue.error.parent_other_project"),
                        ));
                        None
                    }
                    Some(parent) => {
                        let mut bad = false;
                        if Some(parent.id) == self_id {
                            errors.push(FormError::field(
                                "parent_issue_id",
                                i18n::t(lang, "issue.error.parent_self"),
                            ));
                            bad = true;
                        }
                        // Cycle guard: walking up from the chosen
                        // parent must not reach self.
                        if let Some(me) = self_id {
                            let mut cur = Some(parent.id);
                            let mut guard = 0;
                            while let Some(cid) = cur {
                                if cid == me {
                                    if !bad {
                                        errors.push(FormError::field(
                                            "parent_issue_id",
                                            i18n::t(lang, "issue.error.parent_cycle"),
                                        ));
                                    }
                                    bad = true;
                                    break;
                                }
                                guard += 1;
                                if guard > 100 {
                                    break;
                                }
                                cur = db::issue_by_id(&conn, cid)
                                    .ok()
                                    .flatten()
                                    .and_then(|i| i.parent_issue_id);
                            }
                        }
                        if bad {
                            None
                        } else {
                            Some(parent.id)
                        }
                    }
                }
            }
        }
    };
    let priority: i64 = field(form, "priority").parse().unwrap_or(2);
    if !(1..=4).contains(&priority) {
        errors.push(FormError::field(
            "priority",
            i18n::t(lang, "issue.error.priority_invalid"),
        ));
    }
    let done_ratio: i64 = field(form, "done_ratio").parse().unwrap_or(0);
    if !(0..=100).contains(&done_ratio) {
        errors.push(FormError::field(
            "done_ratio",
            i18n::t(lang, "issue.error.ratio_range"),
        ));
    }
    let start_date = match parse_date_field(form, "start_date", lang) {
        Ok(v) => v,
        Err(msg) => {
            errors.push(FormError::field("start_date", msg));
            None
        }
    };
    let due_date = match parse_date_field(form, "due_date", lang) {
        Ok(v) => v,
        Err(msg) => {
            errors.push(FormError::field("due_date", msg));
            None
        }
    };
    let estimated_hours = match parse_hours_field(form, "estimated_hours", lang) {
        Ok(v) => v,
        Err(msg) => {
            errors.push(FormError::field("estimated_hours", msg));
            None
        }
    };
    drop(conn);
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(IssueFields {
        tracker_id: tracker_id.unwrap_or(0),
        subject,
        description: field(form, "description"),
        assignee_id,
        priority,
        start_date,
        due_date,
        estimated_hours,
        done_ratio,
        parent_issue_id,
    })
}

pub async fn create_issue_submit(state: AppState, req: Request) -> Response {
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
    let copy_from = field(&form, "copy_from").trim().parse::<i64>().ok();
    let fields = match parse_issue_fields(&state, &ctx, &form, None) {
        Ok(f) => f,
        Err(errors) => {
            let values = IssueFormValues::from_form(&form);
            return render_new_issue_page(&state, &ctx, &values, &errors, 400, "", copy_from);
        }
    };
    let created = {
        let conn = state.db.lock().unwrap();
        let status_id = match db::default_status_id(&conn) {
            Ok(Some(id)) => id,
            _ => {
                let msg = i18n::t(&ctx.user.locale, "issue.error.no_default_status");
                return err_page(&ctx.user, &ctx.csrf, 500, &msg);
            }
        };
        let new = db::NewIssue {
            project_id: ctx.project.id,
            tracker_id: fields.tracker_id,
            status_id,
            subject: fields.subject,
            description: fields.description,
            author_id: ctx.user.id,
            assignee_id: fields.assignee_id,
            priority: fields.priority,
            start_date: fields.start_date,
            due_date: fields.due_date,
            estimated_hours: fields.estimated_hours,
            done_ratio: fields.done_ratio,
            parent_issue_id: fields.parent_issue_id,
        };
        match db::create_issue(&conn, &new) {
            Ok(id) => {
                let _ = db::add_journal(&conn, id, ctx.user.id, None, "チケットを作成");
                // Copy bookkeeping: link the copy to
                // its source. Only a same-project source counts;
                // a posted id is never trusted on its own.
                if let Some(src_id) = copy_from {
                    if let Ok(Some(src)) = db::issue_by_id(&conn, src_id) {
                        if src.project_id == ctx.project.id && src.id != id {
                            let _ = db::add_issue_relation(
                                &conn,
                                id,
                                src_id,
                                "copied_from",
                                ctx.user.id,
                            );
                        }
                    }
                }
                db::issue_by_id(&conn, id).ok().flatten()
            }
            Err(_) => None,
        }
    };
    if let Some(issue) = &created {
        crate::sarutahiko::emit(crate::sarutahiko::Event::issue(
            "issue.created",
            ctx.project.id,
            ctx.user.id,
            issue.id,
        ));
        crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::issue(
            "issue.created",
            ctx.project.id,
            ctx.user.id,
            issue.id,
        ));
        // Notifications: assignment + description
        // mentions for the new issue.
        let conn = state.db.lock().unwrap();
        crate::kotoshironushi::issue_created(&state, &conn, issue, &ctx.user);
    }
    match created {
        Some(issue) => web::redirect(&format!("/{}/issues/{}", ctx.project.key, issue.number)),
        None => {
            let msg = i18n::t(&ctx.user.locale, "issue.error.create_failed");
            err_page(&ctx.user, &ctx.csrf, 500, &msg)
        }
    }
}

// ---------- detail ----------

pub async fn issue_detail_page(state: AppState, req: Request) -> Response {
    render_issue_detail(&state, &req, DetailState::default())
}

/// Extra state for a detail-page re-render: a failed time-entry
/// form or a failed relation add.
#[derive(Default)]
pub(crate) struct DetailState {
    pub time: Option<TimeFormState>,
    pub rel_error: Option<String>,
}

/// Submitted time-entry values plus their validation errors, used
/// to re-render the detail page after a failed time-entry create
/// with the input kept, as on the other embedded forms.
/// Everything else on the page is rendered
/// exactly as the plain detail view renders it.
struct TimeFormState {
    values: TimeFormValues,
    errors: Vec<FormError>,
}

fn render_issue_detail(
    state: &AppState,
    req: &Request,
    detail: DetailState,
) -> Response {
    let (time_values, time_errors): (Option<TimeFormValues>, Vec<FormError>) =
        match detail.time {
            Some(s) => (Some(s.values), s.errors),
            None => (None, Vec::new()),
        };
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    let trackers = db::list_trackers(&conn).unwrap_or_default();
    let statuses = db::list_statuses(&conn).unwrap_or_default();
    let members = db::members_with_ids(&conn, ctx.project.id).unwrap_or_default();
    let all = db::all_issues(&conn, ctx.project.id).unwrap_or_default();
    let journals = db::list_journals(&conn, issue.id).unwrap_or_default();
    let links = db::issue_commit_links(&conn, issue.id).unwrap_or_default();
    let pr_links = db::prs_for_issue(&conn, issue.id).unwrap_or_default();
    let time_entries = db::list_time_entries(&conn, issue.id).unwrap_or_default();
    let spent_total = db::spent_hours_for_issue(&conn, issue.id).unwrap_or(0.0);

    // ----- relations -----
    let relations = db::list_issue_relations(&conn, issue.id).unwrap_or_default();
    let mut relations_html = format!("<h2>{}</h2>", i18n::t(lang, "relation.title"));
    if relations.is_empty() {
        relations_html.push_str(&format!("<p>{}</p>", i18n::t(lang, "relation.none")));
    } else {
        relations_html.push_str("<ul>");
        for (rel, other_id, display) in &relations {
            let (other_number, other_subject) = all
                .iter()
                .find(|i| i.id == *other_id)
                .map(|i| (i.number, i.subject.clone()))
                .unwrap_or((0, String::new()));
            let delete_form = if can_write(&ctx.role) {
                format!(
                    " <form method=\"post\" action=\"/{key}/issues/{num}/relations/{rid}/delete\" class=\"inline\">{csrf}<button type=\"submit\">{delete}</button></form>",
                    key = esc(&ctx.project.key),
                    num = issue.number,
                    rid = rel.id,
                    csrf = web::csrf_field(&ctx.csrf),
                    delete = i18n::t(lang, "common.delete"),
                )
            } else {
                String::new()
            };
            relations_html.push_str(&format!(
                "<li>{label}: <a href=\"/{key}/issues/{onum}\">#{onum} {osubject}</a>{delete_form}</li>",
                label = i18n::t(lang, &format!("relation.type.{display}")),
                key = esc(&ctx.project.key),
                onum = other_number,
                osubject = esc(&other_subject),
                delete_form = delete_form,
            ));
        }
        relations_html.push_str("</ul>");
    }
    if can_write(&ctx.role) {
        if let Some(e) = &detail.rel_error {
            relations_html.push_str(&format!(
                "<p class=\"err\" role=\"alert\">{}</p>",
                esc(e)
            ));
        }
        let mut type_opts = String::new();
        for ty in ["relates", "blocks", "duplicates"] {
            type_opts.push_str(&format!(
                "<option value=\"{ty}\">{label}</option>",
                ty = ty,
                label = i18n::t(lang, &format!("relation.type.{ty}")),
            ));
        }
        relations_html.push_str(&format!(
            "<form method=\"post\" action=\"/{key}/issues/{num}/relations\">{csrf}<p>\
             <label>{number_label} <input name=\"other_number\" size=\"6\" required></label> \
             <label>{type_label} <select name=\"relation_type\">{type_opts}</select></label> \
             <button type=\"submit\">{add}</button></p></form>",
            key = esc(&ctx.project.key),
            num = issue.number,
            csrf = web::csrf_field(&ctx.csrf),
            number_label = i18n::t(lang, "relation.number"),
            type_label = i18n::t(lang, "relation.type_label"),
            type_opts = type_opts,
            add = i18n::t(lang, "relation.add"),
        ));
    }

    // ----- milestone -----
    let current_milestone = db::issue_milestone(&conn, issue.id).unwrap_or(None);
    let milestone_name = current_milestone
        .as_ref()
        .map(|m| {
            format!(
                "<a href=\"/{}/milestones\">{}</a>",
                esc(&ctx.project.key),
                esc(&m.name)
            )
        })
        .unwrap_or_else(|| i18n::t(lang, "milestone.unassigned"));
    let mut milestone_html = format!(
        "<h2>{}</h2><p>{}</p>",
        i18n::t(lang, "milestone.title"),
        milestone_name
    );
    if can_write(&ctx.role) {
        let project_milestones =
            db::list_milestones(&conn, ctx.project.id).unwrap_or_default();
        let current_id = current_milestone.as_ref().map(|m| m.id);
        let mut opts = format!(
            "<option value=\"\"{}>{}</option>",
            if current_id.is_none() { " selected" } else { "" },
            i18n::t(lang, "milestone.unassigned")
        );
        for m in &project_milestones {
            opts.push_str(&format!(
                "<option value=\"{}\"{}>{}</option>",
                m.id,
                if current_id == Some(m.id) { " selected" } else { "" },
                esc(&m.name)
            ));
        }
        milestone_html.push_str(&format!(
            "<form method=\"post\" action=\"/{key}/issues/{num}/milestone\">{csrf}<p>\
             <label>{label} <select name=\"milestone_id\">{opts}</select></label> \
             <button type=\"submit\">{assign}</button></p></form>",
            key = esc(&ctx.project.key),
            num = issue.number,
            csrf = web::csrf_field(&ctx.csrf),
            label = i18n::t(lang, "milestone.title"),
            opts = opts,
            assign = i18n::t(lang, "milestone.assign"),
        ));
    }

    // Copy link: the create form pre-filled from this
    // issue via the existing from_issue machinery.
    let copy_link = if can_write(&ctx.role) {
        format!(
            "<p><a href=\"/{key}/issues/new?copy_from={num}\">{label}</a></p>",
            key = esc(&ctx.project.key),
            num = issue.number,
            label = i18n::t(lang, "template.copy_link"),
        )
    } else {
        String::new()
    };

    let lctx = link_ctx(&conn, &ctx.project);
    let tracker_name = trackers
        .iter()
        .find(|t| t.id == issue.tracker_id)
        .map(|t| t.name.clone())
        .unwrap_or_default();
    let status = statuses.iter().find(|s| s.id == issue.status_id);
    let status_badge = status
        .map(|s| {
            format!(
                "<span class=\"badge {}\">{}</span>",
                if s.is_closed { "st-closed" } else { "st-open" },
                esc(&s.name)
            )
        })
        .unwrap_or_default();
    let priority_badge = format!(
        "<span class=\"badge pri-{}\">{}</span>",
        issue.priority,
        i18n::priority(lang, issue.priority)
    );
    let parent_html = match issue.parent_issue_id {
        Some(pid) => match all.iter().find(|i| i.id == pid) {
            Some(p) => format!(
                "<a href=\"/{}/issues/{}\">#{} {}</a>",
                esc(&ctx.project.key),
                p.number,
                p.number,
                esc(&p.subject)
            ),
            None => "－".to_string(),
        },
        None => "－".to_string(),
    };
    let meta = format!(
        "<table class=\"attrs\">\
         <tr><th>{}</th><td>{}</td><th>{}</th><td>{}</td></tr>\
         <tr><th>{}</th><td>{}</td><th>{}</th><td><span class=\"pbar\"><span class=\"pfill\" style=\"width:{}%\"></span></span>{}%</td></tr>\
         <tr><th>{}</th><td>{}</td><th>{}</th><td>{}</td></tr>\
         <tr><th>{}</th><td>{}</td><th>{}</th><td>{}</td></tr>\
         <tr><th>{}</th><td>{}</td><th>{}</th><td>{}</td></tr>\
         <tr><th>{}</th><td colspan=\"3\">{}</td></tr>\
         <tr><th>{}</th><td>{}</td><th>{}</th><td>{}</td></tr></table>",
        i18n::t(lang, "common.tracker"),
        esc(&tracker_name),
        i18n::t(lang, "common.status"),
        status_badge,
        i18n::t(lang, "common.priority"),
        priority_badge,
        i18n::t(lang, "common.progress"),
        issue.done_ratio,
        issue.done_ratio,
        i18n::t(lang, "issue.meta.author"),
        user_label_html(&conn, Some(issue.author_id)),
        i18n::t(lang, "common.assignee"),
        user_label_html(&conn, issue.assignee_id),
        i18n::t(lang, "common.start_date"),
        esc(issue.start_date.as_deref().unwrap_or("－")),
        i18n::t(lang, "common.due_date"),
        esc(issue.due_date.as_deref().unwrap_or("－")),
        i18n::t(lang, "issue.meta.est_hours"),
        issue
            .estimated_hours
            .map(|h| i18n::tf(lang, "common.hours_value", &[("hours", &fmt_hours(h))]))
            .unwrap_or_else(|| "－".to_string()),
        i18n::t(lang, "issue.parent_label"),
        parent_html,
        i18n::t(lang, "issue.meta.spent_hours"),
        match issue.estimated_hours {
            Some(est) => i18n::tf(
                lang,
                "issue.spent_with_est",
                &[
                    ("spent", &fmt_hours(spent_total)),
                    ("est", &fmt_hours(est)),
                    ("diff", &fmt_hours(spent_total - est)),
                ],
            ),
            None => i18n::tf(lang, "common.hours_value", &[("hours", &fmt_hours(spent_total))]),
        },
        i18n::t(lang, "issue.meta.created"),
        fmt_ts(issue.created_at),
        i18n::t(lang, "issue.meta.updated"),
        fmt_ts(issue.updated_at)
    );
    let mut commits_html = String::new();
    if !links.is_empty() {
        commits_html.push_str(&format!("<h2>{}</h2><ul>", i18n::t(lang, "issue.commits")));
        for (repo_project_key, repo_name, hash) in &links {
            let short: String = hash.chars().take(8).collect();
            commits_html.push_str(&format!(
                "<li><a href=\"/{}/{}/commit/{}\"><code>{}</code></a>（{}）</li>",
                esc(repo_project_key),
                esc(repo_name),
                esc(hash),
                esc(&short),
                esc(repo_name)
            ));
        }
        commits_html.push_str("</ul>");
    }
    let mut pulls_html = String::new();
    if !pr_links.is_empty() {
        pulls_html.push_str(&format!("<h2>{}</h2><ul>", i18n::t(lang, "issue.pulls")));
        for (repo_project_key, repo_name, pr_number, pr_title, pr_status) in &pr_links {
            pulls_html.push_str(&format!(
                "<li><a href=\"/{}/{}/pulls/{}\">{} #{}: {}</a>（{}）</li>",
                esc(repo_project_key),
                esc(repo_name),
                pr_number,
                esc(repo_name),
                pr_number,
                esc(pr_title),
                esc(&i18n::t(lang, &format!("pulls.status.{pr_status}")))
            ));
        }
        pulls_html.push_str("</ul>");
    }
    let mut journal_html = format!("<h2>{}</h2>", i18n::t(lang, "issue.history"));
    if journals.is_empty() {
        journal_html.push_str(&format!("<p>{}</p>", i18n::t(lang, "issue.no_history")));
    }
    for j in &journals {
        journal_html.push_str(&format!(
            "<div class=\"journal\"><p><strong>{}</strong> · {}</p>",
            user_label_html(&conn, Some(j.user_id)),
            fmt_ts(j.created_at)
        ));
        if !j.details.is_empty() {
            let mut items = String::new();
            for line in j.details.lines().filter(|l| !l.trim().is_empty()) {
                items.push_str(&format!("<li>{}</li>", esc(line)));
            }
            journal_html.push_str(&format!("<ul>{}</ul>", items));
        }
        if let Some(comment) = &j.comment {
            if !comment.trim().is_empty() {
                journal_html.push_str(&markdown::render_markdown_linked(comment, &lctx));
                if j.user_id == ctx.user.id || ctx.role == "admin" {
                    journal_html.push_str(&format!(
                        "<a href=\"/{key}/issues/{num}/comments/{jid}/edit\">{edit}</a> \
                         <form method=\"post\" action=\"/{key}/issues/{num}/comments/{jid}/delete\" class=\"inline-form\">{csrf}\
                         <button type=\"submit\">{delete}</button></form>",
                        key = esc(&ctx.project.key),
                        num = issue.number,
                        jid = j.id,
                        csrf = csrf_field(&ctx.csrf),
                        edit = i18n::t(lang, "issue.note.edit"),
                        delete = i18n::t(lang, "issue.note.delete")
                    ));
                }
            }
        }
        journal_html.push_str("</div>");
    }

    // ---- time entries section ----
    let mut time_html = format!("<h2>{}</h2>", i18n::t(lang, "issue.time.title"));
    if time_entries.is_empty() {
        time_html.push_str(&format!("<p>{}</p>", i18n::t(lang, "issue.time.none")));
    } else {
        time_html.push_str(&format!(
            "<table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th class=\"num\">{}</th><th>{}</th><th></th></tr>",
            i18n::t(lang, "common.date"),
            i18n::t(lang, "time.col.user"),
            i18n::t(lang, "common.activity"),
            i18n::t(lang, "common.hours"),
            i18n::t(lang, "common.comment")
        ));
        for e in &time_entries {
            let manage = if e.user_id == ctx.user.id || ctx.role == "admin" {
                format!(
                    "<a href=\"/{key}/issues/{num}/time_entries/{eid}/edit\">{edit}</a> \
                     <form method=\"post\" action=\"/{key}/issues/{num}/time_entries/{eid}/delete\" class=\"inline-form\">{csrf}\
                     <button type=\"submit\">{delete}</button></form>",
                    key = esc(&ctx.project.key),
                    num = issue.number,
                    eid = e.id,
                    csrf = csrf_field(&ctx.csrf),
                    edit = i18n::t(lang, "common.edit"),
                    delete = i18n::t(lang, "common.delete")
                )
            } else {
                String::new()
            };
            time_html.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td class=\"num\">{}</td><td>{}</td><td>{}</td></tr>",
                esc(&e.spent_on),
                user_label_html(&conn, Some(e.user_id)),
                esc(&e.activity),
                fmt_hours(e.hours),
                esc(&e.comment),
                manage
            ));
        }
        time_html.push_str(&format!(
            "<tr><th colspan=\"3\">{}</th><th class=\"num\">{}</th><td colspan=\"2\"></td></tr></table>",
            i18n::t(lang, "time.total"),
            fmt_hours(spent_total)
        ));
    }
    if can_write(&ctx.role) {
        // The fresh page renders this form with defaults (today,
        // the first activity); after a failed create the submitted
        // values are restored instead and the errors are summarized
        // above the form and repeated under their fields.
        let t_values = time_values.unwrap_or_else(|| TimeFormValues {
            spent_on: today_local(),
            hours: String::new(),
            activity: "開発".to_string(),
            comment: String::new(),
        });
        let project_activities =
            db::project_time_activities(&conn, ctx.project.id).unwrap_or_default();
        time_html.push_str(&error_summary(lang, &time_errors));
        time_html.push_str(&format!(
            "<form method=\"post\" action=\"/{key}/issues/{num}/time_entries\">{csrf}\
             <p><label>{date_label} <input type=\"date\" id=\"field-spent_on\" name=\"spent_on\" value=\"{spent_on}\"></label>{spent_err} \
             <label>{hours_label} <input id=\"field-hours\" name=\"hours\" size=\"5\" value=\"{hours}\" placeholder=\"{hours_ph}\"></label>{hours_err} \
             <label>{activity_label} <select id=\"field-activity\" name=\"activity\">{activity_opts}</select></label>{activity_err} \
             <label>{comment_label} <input id=\"field-comment\" name=\"comment\" size=\"30\" value=\"{comment}\"></label> \
             <button type=\"submit\">{submit_label}</button></p></form>",
            key = esc(&ctx.project.key),
            num = issue.number,
            csrf = csrf_field(&ctx.csrf),
            date_label = i18n::t(lang, "common.date"),
            spent_on = esc(&t_values.spent_on),
            spent_err = field_error(&time_errors, "spent_on"),
            hours_label = i18n::t(lang, "common.hours"),
            hours = esc(&t_values.hours),
            hours_ph = i18n::t(lang, "time.hours_placeholder"),
            hours_err = field_error(&time_errors, "hours"),
            activity_label = i18n::t(lang, "common.activity"),
            activity_opts = activity_options(&project_activities, &t_values.activity),
            activity_err = field_error(&time_errors, "activity"),
            comment_label = i18n::t(lang, "common.comment"),
            comment = esc(&t_values.comment),
            submit_label = i18n::t(lang, "time.submit")
        ));
    }
    drop(conn);

    let forms = if can_write(&ctx.role) {
        let conn = state.db.lock().unwrap();
        let allowed = db::allowed_next_statuses(&conn, issue.tracker_id, issue.status_id)
            .unwrap_or_default();
        drop(conn);
        let mut status_choices: Vec<IssueStatus> = Vec::new();
        if let Some(cur) = status {
            status_choices.push(cur.clone());
        }
        for s in allowed {
            if s.id != issue.status_id {
                status_choices.push(s);
            }
        }
        // Saved-reply picker: a plain GET form that
        // reloads this page with ?reply=<id>, pre-filling the
        // comment box. Only the owner's own replies are offered.
        let (reply_picker, comment_prefill) = {
            let conn = state.db.lock().unwrap();
            let replies = db::list_saved_replies(&conn, ctx.user.id).unwrap_or_default();
            let prefill = req
                .query_get("reply")
                .and_then(|v| v.parse::<i64>().ok())
                .and_then(|id| replies.iter().find(|r| r.id == id))
                .map(|r| r.body.clone());
            let picker = if replies.is_empty() {
                String::new()
            } else {
                let mut opts = String::new();
                for r in &replies {
                    opts.push_str(&format!(
                        "<option value=\"{}\">{}</option>",
                        r.id,
                        esc(&r.title)
                    ));
                }
                format!(
                    "<form method=\"get\" action=\"/{}/issues/{}\"><p><label>{} \
                     <select name=\"reply\">{}</select></label> \
                     <button type=\"submit\">{}</button></p></form>",
                    esc(&ctx.project.key),
                    issue.number,
                    i18n::t(lang, "replies.choose"),
                    opts,
                    i18n::t(lang, "replies.insert")
                )
            };
            (picker, prefill.unwrap_or_default())
        };
        format!(
            "<h2>{edit_title}</h2><form method=\"post\" class=\"vform\" action=\"/{key}/issues/{num}/update\">{csrf}\
             <p><label>{status_label} <select id=\"field-status_id\" name=\"status_id\">{status_opts}</select></label></p>\
             {fields}\
             <p><button type=\"submit\" class=\"btn-primary\">{update_label}</button></p></form>\
             <h2>{comment_title}</h2>{reply_picker}<form method=\"post\" action=\"/{key}/issues/{num}/comments\">{csrf}\
             <p><textarea name=\"comment\" rows=\"4\" cols=\"70\" required>{comment_prefill}</textarea></p>\
             <p>{quick_hint}</p>\
             <p><button type=\"submit\" class=\"btn-primary\">{comment_submit}</button></p></form>",
            edit_title = i18n::t(lang, "common.edit"),
            key = esc(&ctx.project.key),
            num = issue.number,
            csrf = csrf_field(&ctx.csrf),
            status_label = i18n::t(lang, "common.status"),
            status_opts = options_for_statuses(&status_choices, issue.status_id),
            fields = issue_form_fields(
                lang,
                &trackers,
                &members,
                &all,
                &IssueFormValues::from_issue(&issue),
                &[],
                true,
                Some(issue.id)
            ),
            update_label = i18n::t(lang, "common.update"),
            comment_title = i18n::t(lang, "issue.comment.title"),
            reply_picker = reply_picker,
            comment_prefill = esc(&comment_prefill),
            quick_hint = i18n::t(lang, "issue.comment.quick_hint"),
            comment_submit = i18n::t(lang, "common.comment_submit")
        )
    } else {
        String::new()
    };

    // AI activity: the journals and time entries on
    // this issue whose author is an AI account, gathered into one
    // section so a human can see at a glance what the AI worker
    // did here. Only past operations are recorded anywhere in the
    // system, so this is a history, not a live progress view; the
    // section renders only when there is something to show.
    let ai_activity_html = {
        // The main guard was dropped before the forms section;
        // this block only needs user lookups, so it takes its own.
        let conn = state.db.lock().unwrap();
        let is_ai = |uid: i64| {
            db::user_by_id(&conn, uid)
                .ok()
                .flatten()
                .map(|u| u.is_ai)
                .unwrap_or(false)
        };
        let mut rows: Vec<(i64, String)> = Vec::new();
        for j in &journals {
            if !is_ai(j.user_id) {
                continue;
            }
            let what = if !j.details.is_empty() {
                j.details.clone()
            } else if let Some(c) = &j.comment {
                let first: String = c.chars().take(80).collect();
                format!("コメント: {first}")
            } else {
                continue;
            };
            rows.push((j.created_at, what));
        }
        for e in &time_entries {
            if !is_ai(e.user_id) {
                continue;
            }
            let mut what = format!("工数 {}h を記録", e.hours);
            if !e.comment.is_empty() {
                what.push_str(&format!(": {}", e.comment));
            }
            rows.push((e.created_at, what));
        }
        if rows.is_empty() {
            String::new()
        } else {
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            let mut s = format!("<h2>{}</h2><ul>", i18n::t(lang, "issue.ai_activity"));
            for (when, what) in &rows {
                s.push_str(&format!(
                    "<li>{} — {}</li>",
                    web::fmt_ts(*when),
                    web::esc(what)
                ));
            }
            s.push_str("</ul>");
            s
        }
    };

    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![
            (
                i18n::t(lang, "issue_list.title"),
                format!("/{}/issues", ctx.project.key),
            ),
            (
                format!("#{}", issue.number),
                format!("/{}/issues/{}", ctx.project.key, issue.number),
            ),
        ],
    );
    let sidebar = crate::web::project_sidebar(state, lang, &ctx.project, &ctx.role, "issues");
    let body = format!(
        "{crumbs}<h1><a href=\"/{key}/issues\">{back}</a> #{num}: {subject}</h1>{meta}{copy_link}\
         <h2>{desc_title}</h2>{desc}{commits}{pulls}{relations}{milestone}{journals}{ai_activity}{time}{forms}",
        crumbs = crumbs,
        key = esc(&ctx.project.key),
        back = i18n::t(lang, "issue_list.title"),
        num = issue.number,
        subject = esc(&issue.subject),
        meta = meta,
        copy_link = copy_link,
        relations = relations_html,
        milestone = milestone_html,
        ai_activity = ai_activity_html,
        desc_title = i18n::t(lang, "issue.description"),
        desc = if issue.description.trim().is_empty() {
            format!("<p>{}</p>", i18n::t(lang, "issue.no_description"))
        } else {
            markdown::render_markdown_linked(&issue.description, &lctx)
        },
        commits = commits_html,
        pulls = pulls_html,
        journals = journal_html,
        time = time_html,
        forms = forms
    );
    web::page_project(
        &format!("#{} {}", issue.number, issue.subject),
        Some(&ctx.user),
        &ctx.csrf,
        &body,
        sidebar,
    )
}

// ---------- update / comment ----------

fn opt_date_label(v: &Option<String>) -> String {
    v.clone().unwrap_or_else(|| "－".to_string())
}

fn opt_hours_label(v: &Option<f64>) -> String {
    v.map(|h| h.to_string()).unwrap_or_else(|| "－".to_string())
}

/// The edit form on its own page, used when an update fails
/// validation: the detail page embeds this form among the history
/// and time entries, so the failure re-render shows just the form
/// (with the submitted values restored) plus the error summary,
/// one click away from the issue itself.
fn render_issue_edit_page(
    state: &AppState,
    ctx: &Ctx,
    issue: &Issue,
    values: &IssueFormValues,
    errors: &[FormError],
    status_selected: Option<i64>,
) -> Response {
    let lang = &ctx.user.locale;
    let (trackers, members, all, status_choices) = {
        let conn = state.db.lock().unwrap();
        let statuses = db::list_statuses(&conn).unwrap_or_default();
        let allowed = db::allowed_next_statuses(&conn, issue.tracker_id, issue.status_id)
            .unwrap_or_default();
        let mut choices: Vec<IssueStatus> = Vec::new();
        if let Some(cur) = statuses.iter().find(|s| s.id == issue.status_id) {
            choices.push(cur.clone());
        }
        for s in allowed {
            if s.id != issue.status_id {
                choices.push(s);
            }
        }
        (
            db::list_trackers(&conn).unwrap_or_default(),
            db::members_with_ids(&conn, ctx.project.id).unwrap_or_default(),
            db::all_issues(&conn, ctx.project.id).unwrap_or_default(),
            choices,
        )
    };
    let selected = status_selected.unwrap_or(issue.status_id);
    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![
            (
                i18n::t(lang, "issue_list.title"),
                format!("/{}/issues", ctx.project.key),
            ),
            (
                format!("#{}", issue.number),
                format!("/{}/issues/{}", ctx.project.key, issue.number),
            ),
        ],
    );
    let sidebar = crate::web::project_sidebar(state, lang, &ctx.project, &ctx.role, "issues");
    let body = format!(
        "{crumbs}<h1>{edit_title}: #{num} {subject}</h1>{summary}\
         <form method=\"post\" class=\"vform\" action=\"/{key}/issues/{num}/update\">{csrf}\
         <p><label>{status_label} <select id=\"field-status_id\" name=\"status_id\">{status_opts}</select></label>{status_err}</p>\
         {fields}\
         <p><button type=\"submit\" class=\"btn-primary\">{update_label}</button></p></form>",
        crumbs = crumbs,
        edit_title = i18n::t(lang, "common.edit"),
        num = issue.number,
        subject = esc(&issue.subject),
        summary = error_summary(lang, errors),
        key = esc(&ctx.project.key),
        csrf = csrf_field(&ctx.csrf),
        status_label = i18n::t(lang, "common.status"),
        status_opts = options_for_statuses(&status_choices, selected),
        status_err = field_error(errors, "status_id"),
        fields = issue_form_fields(
            lang,
            &trackers,
            &members,
            &all,
            values,
            errors,
            true,
            Some(issue.id)
        ),
        update_label = i18n::t(lang, "common.update")
    );
    let title = i18n::t(lang, "common.edit");
    let mut resp = web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar);
    resp.status = 400;
    resp
}

pub async fn update_issue_submit(state: AppState, req: Request) -> Response {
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
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    // Collect the field errors and the status errors together so the
    // re-rendered edit form can list them all at once.
    let mut errors: Vec<FormError> = Vec::new();
    let fields = match parse_issue_fields(&state, &ctx, &form, Some(issue.id)) {
        Ok(f) => Some(f),
        Err(e) => {
            errors.extend(e);
            None
        }
    };
    let new_status_id: Option<i64> = match field(&form, "status_id").parse() {
        Ok(v) => Some(v),
        Err(_) => {
            errors.push(FormError::field(
                "status_id",
                i18n::t(&ctx.user.locale, "issue.error.status_invalid"),
            ));
            None
        }
    };
    let conn = state.db.lock().unwrap();
    // Workflow enforcement: staying in place is always fine; moving needs
    // an allowed transition for this tracker.
    if let Some(ns) = new_status_id {
        if ns != issue.status_id
            && !db::can_transition(&conn, issue.tracker_id, issue.status_id, ns).unwrap_or(false)
        {
            errors.push(FormError::field(
                "status_id",
                i18n::t(&ctx.user.locale, "issue.error.transition"),
            ));
        }
    }
    if !errors.is_empty() {
        drop(conn);
        let values = IssueFormValues::from_form(&form);
        return render_issue_edit_page(
            &state,
            &ctx,
            &issue,
            &values,
            &errors,
            new_status_id,
        );
    }
    let fields = fields.expect("fields are present when there are no errors");
    let new_status_id = new_status_id.expect("status is present when there are no errors");
    let status_name = |id: i64| {
        db::status_by_id(&conn, id)
            .ok()
            .flatten()
            .map(|s| s.name)
            .unwrap_or_default()
    };
    let parent_label = |pid: Option<i64>| -> String {
        match pid {
            None => "－".to_string(),
            Some(id) => db::issue_by_id(&conn, id)
                .ok()
                .flatten()
                .map(|p| format!("#{}", p.number))
                .unwrap_or_else(|| "－".to_string()),
        }
    };
    let mut changes: Vec<String> = Vec::new();
    if new_status_id != issue.status_id {
        changes.push(format!(
            "ステータス: {} → {}",
            status_name(issue.status_id),
            status_name(new_status_id)
        ));
    }
    if fields.subject != issue.subject {
        changes.push(format!("題名: {} → {}", issue.subject, fields.subject));
    }
    if fields.assignee_id != issue.assignee_id {
        changes.push(format!(
            "担当者: {} → {}",
            user_label(&conn, issue.assignee_id),
            user_label(&conn, fields.assignee_id)
        ));
    }
    if fields.priority != issue.priority {
        changes.push(format!(
            "優先度: {} → {}",
            db::priority_label(issue.priority),
            db::priority_label(fields.priority)
        ));
    }
    if fields.start_date != issue.start_date {
        changes.push(format!(
            "開始日: {} → {}",
            opt_date_label(&issue.start_date),
            opt_date_label(&fields.start_date)
        ));
    }
    if fields.due_date != issue.due_date {
        changes.push(format!(
            "期日: {} → {}",
            opt_date_label(&issue.due_date),
            opt_date_label(&fields.due_date)
        ));
    }
    if fields.estimated_hours != issue.estimated_hours {
        changes.push(format!(
            "予定工数: {} → {}",
            opt_hours_label(&issue.estimated_hours),
            opt_hours_label(&fields.estimated_hours)
        ));
    }
    if fields.done_ratio != issue.done_ratio {
        changes.push(format!("進捗率: {}% → {}%", issue.done_ratio, fields.done_ratio));
    }
    if fields.parent_issue_id != issue.parent_issue_id {
        changes.push(format!(
            "親チケット: {} → {}",
            parent_label(issue.parent_issue_id),
            parent_label(fields.parent_issue_id)
        ));
    }
    if fields.description != issue.description {
        changes.push("説明を更新".to_string());
    }
    let updated = Issue {
        tracker_id: issue.tracker_id, // tracker is fixed after creation
        status_id: new_status_id,
        subject: fields.subject,
        description: fields.description,
        assignee_id: fields.assignee_id,
        priority: fields.priority,
        start_date: fields.start_date,
        due_date: fields.due_date,
        estimated_hours: fields.estimated_hours,
        done_ratio: fields.done_ratio,
        parent_issue_id: fields.parent_issue_id,
        ..issue.clone()
    };
    if !changes.is_empty() {
        let changes_text = changes.join("\n");
        let _ = db::update_issue(&conn, &updated);
        let _ = db::add_journal(&conn, issue.id, ctx.user.id, None, &changes_text);
        // Notifications: assignment / status change,
        // diffed against the pre-edit row.
        crate::kotoshironushi::issue_changed(&state, &conn, &issue, &updated, &ctx.user);
        crate::sarutahiko::emit(
            crate::sarutahiko::Event::issue(
                "issue.updated",
                ctx.project.id,
                ctx.user.id,
                issue.id,
            )
            .with_changes(changes_text),
        );
        crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::issue(
            "issue.updated",
            ctx.project.id,
            ctx.user.id,
            issue.id,
        ));
    }
    web::redirect(&format!("/{}/issues/{}", ctx.project.key, issue.number))
}

// ---------- quick actions in comments ----------
//
// A comment may carry line-leading commands (Redmine/Slack
// style): /assign @login, /due YYYY-MM-DD, /spend 1.5h, /close,
// /reopen. Lines are read in order against a working copy of the
// issue; a line counts as a command only when it parses *and* its
// precondition holds at its turn (the assignee exists and is a
// project member, the date is real, the duration fits the
// time-entry rules, the status move is an allowed transition).
// Anything else — unknown commands included — stays in the
// comment text verbatim. Executed changes go through the normal
// journal path, with the same detail lines the edit form writes,
// so history and plugin events look exactly like a manual edit.
// The web comment form and the REST API (which the AI worker
// posts through) share this one implementation.

pub(crate) struct QuickOutcome {
    /// The journal row written (0 when nothing was recorded).
    pub journal_id: i64,
    /// The comment text with the executed command lines removed.
    pub remaining: String,
    /// Whether the issue row itself changed.
    pub changed: bool,
    /// The journal detail lines of the field changes (and spends).
    pub changes_text: String,
    /// The last time entry a /spend created, if any.
    pub spent_entry: Option<i64>,
    /// How many command lines executed.
    pub executed: usize,
    /// The remaining text duplicates a note the same author posted
    /// on this issue moments ago (double-submit guard): no side
    /// effects were applied at all.
    pub duplicate: bool,
}

/// "1.5h" / "2h" / "30m" / "1h30m" / "1.5" (bare = hours) -> hours,
/// under the time-entry rules (> 0, at most 999, quarter-hour
/// steps).
fn parse_spend_duration(s: &str) -> Option<f64> {
    let s = s.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    let minutes: f64 = if let Some(hpos) = s.find('h') {
        let hours: f64 = s[..hpos].parse().ok()?;
        let rest = &s[hpos + 1..];
        let mins: f64 = if rest.is_empty() {
            0.0
        } else if let Some(m) = rest.strip_suffix('m') {
            m.parse().ok()?
        } else {
            return None;
        };
        hours * 60.0 + mins
    } else if let Some(m) = s.strip_suffix('m') {
        m.parse().ok()?
    } else {
        s.parse::<f64>().ok()? * 60.0
    };
    let hours = minutes / 60.0;
    if hours > 0.0 && hours <= 999.0 && (hours * 4.0).fract() == 0.0 {
        Some(hours)
    } else {
        None
    }
}

fn status_name_of(
    conn: &db::Connection,
    statuses: &[IssueStatus],
    id: i64,
) -> String {
    statuses
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.name.clone())
        .unwrap_or_else(|| {
            db::status_by_id(conn, id)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_default()
        })
}

pub(crate) fn apply_comment_with_quick_actions(
    conn: &db::Connection,
    issue: &Issue,
    user_id: i64,
    body: &str,
    today: &str,
) -> QuickOutcome {
    let members = db::members_with_ids(conn, issue.project_id).unwrap_or_default();
    let statuses = db::list_statuses(conn).unwrap_or_default();
    let mut work = issue.clone();
    let mut remaining_lines: Vec<&str> = Vec::new();
    let mut details: Vec<String> = Vec::new();
    let mut spends: Vec<f64> = Vec::new();
    let mut executed = 0usize;

    for line in body.lines() {
        let t = line.trim();
        let toks: Vec<&str> = t.split_whitespace().collect();
        let mut consumed = false;
        if t.starts_with('/') && !toks.is_empty() {
            match toks[0] {
                "/assign" if toks.len() == 2 => {
                    let login = toks[1].trim_start_matches('@');
                    if let Some((uid, ..)) =
                        members.iter().find(|(_, l, ..)| l.as_str() == login)
                    {
                        let uid = *uid;
                        if work.assignee_id != Some(uid) {
                            details.push(format!(
                                "担当者: {} → {}",
                                user_label(conn, work.assignee_id),
                                user_label(conn, Some(uid))
                            ));
                            work.assignee_id = Some(uid);
                        }
                        executed += 1;
                        consumed = true;
                    }
                }
                "/due" if toks.len() == 2 => {
                    let d = toks[1];
                    let (mm, dd) = (
                        d.get(5..7).and_then(|s| s.parse::<i64>().ok()),
                        d.get(8..10).and_then(|s| s.parse::<i64>().ok()),
                    );
                    let real = valid_date(d)
                        && matches!(mm, Some(1..=12))
                        && matches!(dd, Some(1..=31));
                    if real && work.due_date.as_deref() != Some(d) {
                        details.push(format!(
                            "期日: {} → {}",
                            opt_date_label(&work.due_date),
                            d
                        ));
                        work.due_date = Some(d.to_string());
                        executed += 1;
                        consumed = true;
                    } else if real {
                        // Already that date: recognized, no change.
                        executed += 1;
                        consumed = true;
                    }
                }
                "/spend" if toks.len() == 2 => {
                    if let Some(hours) = parse_spend_duration(toks[1]) {
                        details.push(format!("工数を登録: {} 時間", fmt_hours(hours)));
                        spends.push(hours);
                        executed += 1;
                        consumed = true;
                    }
                }
                "/close" if toks.len() == 1 => {
                    let current_closed = statuses
                        .iter()
                        .find(|s| s.id == work.status_id)
                        .map(|s| s.is_closed)
                        .unwrap_or(false);
                    if !current_closed {
                        let allowed = db::allowed_next_statuses(
                            conn,
                            work.tracker_id,
                            work.status_id,
                        )
                        .unwrap_or_default();
                        let target = allowed
                            .iter()
                            .find(|s| s.is_closed && s.name == "完了")
                            .or_else(|| allowed.iter().find(|s| s.is_closed));
                        if let Some(target) = target {
                            details.push(format!(
                                "ステータス: {} → {}",
                                status_name_of(conn, &statuses, work.status_id),
                                target.name
                            ));
                            work.status_id = target.id;
                            executed += 1;
                            consumed = true;
                        }
                    }
                }
                "/reopen" if toks.len() == 1 => {
                    let current_closed = statuses
                        .iter()
                        .find(|s| s.id == work.status_id)
                        .map(|s| s.is_closed)
                        .unwrap_or(false);
                    if current_closed {
                        let allowed = db::allowed_next_statuses(
                            conn,
                            work.tracker_id,
                            work.status_id,
                        )
                        .unwrap_or_default();
                        let open: Vec<&IssueStatus> =
                            allowed.iter().filter(|s| !s.is_closed).collect();
                        let default_id = db::default_status_id(conn).ok().flatten();
                        let target = open
                            .iter()
                            .find(|s| Some(s.id) == default_id)
                            .or_else(|| open.first());
                        if let Some(target) = target {
                            details.push(format!(
                                "ステータス: {} → {}",
                                status_name_of(conn, &statuses, work.status_id),
                                target.name
                            ));
                            work.status_id = target.id;
                            executed += 1;
                            consumed = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if !consumed {
            remaining_lines.push(line);
        }
    }

    let remaining = remaining_lines.join("\n").trim().to_string();
    // Double-submit guard: the same author posting the identical
    // remaining text on this issue within 10 seconds is the same
    // submission sent twice (retried request, double click), not a
    // new note. Bail out before any side effect — no issue update,
    // no time entry, no journal row.
    if !remaining.is_empty()
        && db::find_recent_duplicate_note(conn, issue.id, user_id, &remaining, 10)
            .map(|found| found.is_some())
            .unwrap_or(false)
    {
        return QuickOutcome {
            journal_id: 0,
            remaining,
            changed: false,
            changes_text: String::new(),
            spent_entry: None,
            executed: 0,
            duplicate: true,
        };
    }
    let changed = work.status_id != issue.status_id
        || work.assignee_id != issue.assignee_id
        || work.due_date != issue.due_date;
    if changed {
        let _ = db::update_issue(conn, &work);
    }
    let mut spent_entry = None;
    for hours in &spends {
        if let Ok(id) = db::create_time_entry(
            conn,
            issue.id,
            user_id,
            today,
            *hours,
            "開発",
            "",
        ) {
            spent_entry = Some(id);
        }
    }
    let changes_text = details.join("\n");
    let comment_opt = if remaining.is_empty() {
        None
    } else {
        Some(remaining.as_str())
    };
    let journal_id = if comment_opt.is_some() || !details.is_empty() || executed > 0 {
        db::add_journal(conn, issue.id, user_id, comment_opt, &changes_text)
            .unwrap_or(0)
    } else {
        0
    };
    QuickOutcome {
        journal_id,
        remaining,
        changed,
        changes_text,
        spent_entry,
        executed,
        duplicate: false,
    }
}

/// Plugin events for a quick-action comment, mirroring what the
/// manual paths emit: issue.updated for field changes, the
/// time-entry event per spend, issue.commented only when text
/// remains.
fn emit_quick_events(ctx: &Ctx, issue: &Issue, outcome: &QuickOutcome) {
    if outcome.changed {
        crate::sarutahiko::emit(
            crate::sarutahiko::Event::issue(
                "issue.updated",
                ctx.project.id,
                ctx.user.id,
                issue.id,
            )
            .with_changes(outcome.changes_text.clone()),
        );
        crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::issue(
            "issue.updated",
            ctx.project.id,
            ctx.user.id,
            issue.id,
        ));
    }
    if let Some(entry_id) = outcome.spent_entry {
        crate::sarutahiko::emit(crate::sarutahiko::Event::time_entry(
            ctx.project.id,
            ctx.user.id,
            issue.id,
            entry_id,
        ));
    }
    if !outcome.remaining.is_empty() {
        crate::sarutahiko::emit(
            crate::sarutahiko::Event::issue(
                "issue.commented",
                ctx.project.id,
                ctx.user.id,
                issue.id,
            )
            .with_comment(outcome.remaining.clone()),
        );
    }
}

pub async fn add_comment_submit(state: AppState, req: Request) -> Response {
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
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let comment = field(&form, "comment");
    if comment.trim().is_empty() {
        let msg = i18n::t(&ctx.user.locale, "issue.error.comment_required");
        return err_page(&ctx.user, &ctx.csrf, 400, &msg);
    }
    let outcome = {
        let conn = state.db.lock().unwrap();
        apply_comment_with_quick_actions(
            &conn,
            &issue,
            ctx.user.id,
            comment.trim(),
            &today_local(),
        )
    };
    if outcome.duplicate {
        let msg = i18n::t(&ctx.user.locale, "issue.error.comment_duplicate");
        return err_page(&ctx.user, &ctx.csrf, 409, &msg);
    }
    emit_quick_events(&ctx, &issue, &outcome);
    // Notifications: mentions in the remaining comment
    // text, plus any assignment/status change the quick actions
    // made (diffed against the pre-comment row).
    {
        let conn = state.db.lock().unwrap();
        if !outcome.remaining.trim().is_empty() {
            crate::kotoshironushi::mentions_issue(&state, &conn, &issue, &ctx.user, &outcome.remaining);
        }
        if let Some(after) = db::issue_by_id(&conn, issue.id).ok().flatten() {
            crate::kotoshironushi::issue_changed(&state, &conn, &issue, &after, &ctx.user);
        }
    }
    web::redirect(&format!("/{}/issues/{}", ctx.project.key, issue.number))
}

// ---------- time entries ----------

struct TimeFields {
    spent_on: String,
    hours: f64,
    activity: String,
    comment: String,
}

/// The raw values a time-entry form renders with (see
/// `IssueFormValues` for why raw text is kept).
struct TimeFormValues {
    spent_on: String,
    hours: String,
    activity: String,
    comment: String,
}

impl TimeFormValues {
    fn from_entry(e: &db::TimeEntry) -> Self {
        TimeFormValues {
            spent_on: e.spent_on.clone(),
            hours: fmt_hours(e.hours),
            activity: e.activity.clone(),
            comment: e.comment.clone(),
        }
    }

    fn from_form(form: &HashMap<String, String>) -> Self {
        TimeFormValues {
            spent_on: field(form, "spent_on"),
            hours: field(form, "hours"),
            activity: field(form, "activity"),
            comment: field(form, "comment"),
        }
    }
}

/// Validate the time-entry fields, collecting every error
/// (same contract as `parse_issue_fields`).
fn parse_time_fields(
    form: &HashMap<String, String>,
    lang: &str,
    activities: &[String],
) -> Result<TimeFields, Vec<FormError>> {
    let mut errors: Vec<FormError> = Vec::new();
    let spent_raw = field(form, "spent_on");
    let spent_on = if spent_raw.trim().is_empty() {
        today_local()
    } else if valid_date(spent_raw.trim()) {
        spent_raw.trim().to_string()
    } else {
        errors.push(FormError::field(
            "spent_on",
            i18n::tf(
                lang,
                "issue.error.date_format",
                &[("value", spent_raw.trim())],
            ),
        ));
        spent_raw.trim().to_string()
    };
    let hours_raw = field(form, "hours");
    let hours: f64 = match hours_raw.trim().parse::<f64>() {
        Ok(h) => {
            if h <= 0.0 || h > 999.0 || ((h * 4.0) - (h * 4.0).round()).abs() >= 1e-9 {
                errors.push(FormError::field(
                    "hours",
                    i18n::t(lang, "time.error.hours_unit"),
                ));
            }
            h
        }
        Err(_) => {
            errors.push(FormError::field(
                "hours",
                i18n::tf(
                    lang,
                    "time.error.hours_numeric",
                    &[("value", hours_raw.trim())],
                ),
            ));
            0.0
        }
    };
    let activity = field(form, "activity");
    if !activities.iter().any(|a| a == &activity) {
        errors.push(FormError::field(
            "activity",
            i18n::t(lang, "time.error.activity_invalid"),
        ));
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(TimeFields {
        spent_on,
        hours,
        activity,
        comment: field(form, "comment").trim().to_string(),
    })
}

fn load_time_entry(
    state: &AppState,
    _ctx: &Ctx,
    req: &Request,
    issue: &Issue,
) -> Result<db::TimeEntry, Response> {
    let entry_id: i64 = req
        .param("entry_id")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    db::time_entry_by_id(&conn, entry_id)
        .ok()
        .flatten()
        .filter(|e| e.issue_id == issue.id)
        .ok_or_else(web::not_found)
}

/// The owner may manage their own entries; project admins may manage all.
fn can_manage_entry(ctx: &Ctx, entry: &db::TimeEntry) -> bool {
    entry.user_id == ctx.user.id || ctx.role == "admin"
}

fn load_journal(
    state: &AppState,
    _ctx: &Ctx,
    req: &Request,
    issue: &Issue,
) -> Result<db::Journal, Response> {
    let comment_id: i64 = req
        .param("comment_id")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    db::journal_by_id(&conn, comment_id)
        .ok()
        .flatten()
        .filter(|j| j.issue_id == issue.id)
        .ok_or_else(web::not_found)
}

/// The owner may manage their own notes; project admins may manage all.
fn can_manage_journal(ctx: &Ctx, journal: &db::Journal) -> bool {
    journal.user_id == ctx.user.id || ctx.role == "admin"
}

fn activity_options(activities: &[String], current: &str) -> String {
    let mut out = String::new();
    for a in activities {
        let sel = if a == current { " selected" } else { "" };
        out.push_str(&format!("<option value=\"{}\"{}>{}</option>", a, sel, a));
    }
    if !current.is_empty() && !activities.iter().any(|a| a == current) {
        out.push_str(&format!(
            "<option value=\"{}\" selected>{}</option>",
            esc(current),
            esc(current)
        ));
    }
    out
}

pub async fn create_time_entry_submit(state: AppState, req: Request) -> Response {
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
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    // The create form is embedded in the issue detail page, so a
    // failure re-renders that whole page (same route parameters)
    // with the submitted values restored and every error
    // summarized above the form, just as on the
    // standalone edit form below.
    let activities = {
        let conn = state.db.lock().unwrap();
        db::project_time_activities(&conn, ctx.project.id).unwrap_or_default()
    };
    let fields = match parse_time_fields(&form, &ctx.user.locale, &activities) {
        Ok(f) => f,
        Err(errors) => {
            let values = TimeFormValues::from_form(&form);
            let mut resp = render_issue_detail(
                &state,
                &req,
                DetailState {
                    time: Some(TimeFormState { values, errors }),
                    ..Default::default()
                },
            );
            resp.status = 400;
            return resp;
        }
    };
    let entry_id = {
        let conn = state.db.lock().unwrap();
        db::create_time_entry(
            &conn,
            issue.id,
            ctx.user.id,
            &fields.spent_on,
            fields.hours,
            &fields.activity,
            &fields.comment,
        )
        .ok()
    };
    if let Some(entry_id) = entry_id {
        crate::sarutahiko::emit(crate::sarutahiko::Event::time_entry(
            ctx.project.id,
            ctx.user.id,
            issue.id,
            entry_id,
        ));
    }
    web::redirect(&format!("/{}/issues/{}", ctx.project.key, issue.number))
}

pub async fn edit_time_entry_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let entry = match load_time_entry(&state, &ctx, &req, &issue) {
        Ok(e) => e,
        Err(r) => return r,
    };
    if !can_manage_entry(&ctx, &entry) {
        return web::forbidden();
    }
    render_time_entry_edit(
        &state,
        &ctx,
        &issue,
        entry.id,
        &TimeFormValues::from_entry(&entry),
        &[],
        200,
    )
}

/// The time-entry edit form, shared by the fresh page and the
/// validation failure re-render (values restored, errors listed).
fn render_time_entry_edit(
    state: &AppState,
    ctx: &Ctx,
    issue: &Issue,
    entry_id: i64,
    values: &TimeFormValues,
    errors: &[FormError],
    status: u16,
) -> Response {
    let lang = &ctx.user.locale;
    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![
            (
                i18n::t(lang, "issue_list.title"),
                format!("/{}/issues", ctx.project.key),
            ),
            (
                format!("#{}", issue.number),
                format!("/{}/issues/{}", ctx.project.key, issue.number),
            ),
            (
                i18n::t(lang, "time_edit.page_title"),
                format!(
                    "/{}/issues/{}/time_entries/{}/edit",
                    ctx.project.key, issue.number, entry_id
                ),
            ),
        ],
    );
    let sidebar = crate::web::project_sidebar(state, lang, &ctx.project, &ctx.role, "issues");
    let body = format!(
        "{crumbs}<h1>{heading}</h1>{summary}\
         <form method=\"post\" action=\"/{key}/issues/{num}/time_entries/{eid}/update\">{csrf}\
         <p><label>{date_label} <input type=\"date\" id=\"field-spent_on\" name=\"spent_on\" value=\"{spent_on}\"></label>{spent_err}</p>\
         <p><label>{hours_label} <input id=\"field-hours\" name=\"hours\" size=\"5\" value=\"{hours}\"></label>{unit_note}{hours_err}</p>\
         <p><label>{activity_label} <select id=\"field-activity\" name=\"activity\">{activity_opts}</select></label>{activity_err}</p>\
         <p><label>{comment_label} <input name=\"comment\" size=\"40\" value=\"{comment}\"></label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{update_label}</button></p></form>",
        heading = i18n::tf(
            lang,
            "time_edit.title",
            &[("number", &issue.number.to_string())]
        ),
        summary = error_summary(lang, errors),
        key = esc(&ctx.project.key),
        num = issue.number,
        eid = entry_id,
        csrf = csrf_field(&ctx.csrf),
        date_label = i18n::t(lang, "common.date"),
        spent_on = esc(&values.spent_on),
        spent_err = field_error(errors, "spent_on"),
        hours_label = i18n::t(lang, "common.hours"),
        hours = esc(&values.hours),
        unit_note = i18n::t(lang, "time.hours_unit_note"),
        hours_err = field_error(errors, "hours"),
        activity_label = i18n::t(lang, "common.activity"),
        activity_opts = activity_options(
            &{
                let conn = state.db.lock().unwrap();
                db::project_time_activities(&conn, ctx.project.id).unwrap_or_default()
            },
            &values.activity
        ),
        activity_err = field_error(errors, "activity"),
        comment_label = i18n::t(lang, "common.comment"),
        comment = esc(&values.comment),
        update_label = i18n::t(lang, "common.update"),
        crumbs = crumbs,
    );
    let title = i18n::t(lang, "time_edit.page_title");
    let mut resp = web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar);
    resp.status = status;
    resp
}

pub async fn update_time_entry_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let entry = match load_time_entry(&state, &ctx, &req, &issue) {
        Ok(e) => e,
        Err(r) => return r,
    };
    if !can_manage_entry(&ctx, &entry) {
        return web::forbidden();
    }
    let activities = {
        let conn = state.db.lock().unwrap();
        db::project_time_activities(&conn, ctx.project.id).unwrap_or_default()
    };
    let fields = match parse_time_fields(&form, &ctx.user.locale, &activities) {
        Ok(f) => f,
        Err(errors) => {
            let values = TimeFormValues::from_form(&form);
            return render_time_entry_edit(&state, &ctx, &issue, entry.id, &values, &errors, 400);
        }
    };
    {
        let conn = state.db.lock().unwrap();
        let updated = db::TimeEntry {
            spent_on: fields.spent_on,
            hours: fields.hours,
            activity: fields.activity,
            comment: fields.comment,
            ..entry
        };
        let _ = db::update_time_entry(&conn, &updated);
    }
    web::redirect(&format!("/{}/issues/{}", ctx.project.key, issue.number))
}

pub async fn delete_time_entry_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let entry = match load_time_entry(&state, &ctx, &req, &issue) {
        Ok(e) => e,
        Err(r) => return r,
    };
    if !can_manage_entry(&ctx, &entry) {
        return web::forbidden();
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_time_entry(&conn, entry.id);
    }
    web::redirect(&format!("/{}/issues/{}", ctx.project.key, issue.number))
}

/// Whether a journal still carries a note body (false once the
/// note has been tombstoned by a deletion).
fn journal_has_note(journal: &db::Journal) -> bool {
    journal
        .comment
        .as_deref()
        .map(|c| !c.trim().is_empty())
        .unwrap_or(false)
}

/// The details line recorded when a note is tombstoned, rendered in
/// the acting user's locale: who deleted the note, whose note it
/// was, and when (ISO 8601 UTC, the same rendering the API uses).
fn note_deleted_record(conn: &db::Connection, ctx: &Ctx, journal: &db::Journal) -> String {
    let author = db::user_by_id(conn, journal.user_id)
        .ok()
        .flatten()
        .map(|u| u.login)
        .unwrap_or_default();
    i18n::tf(
        &ctx.user.locale,
        "issue.note.deleted_record",
        &[
            ("deleter", &ctx.user.login),
            ("author", &author),
            ("at", &crate::web::fmt_iso(db::now_unix())),
        ],
    )
}

pub async fn edit_issue_comment_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let journal = match load_journal(&state, &ctx, &req, &issue) {
        Ok(j) => j,
        Err(r) => return r,
    };
    if !can_manage_journal(&ctx, &journal) {
        return web::forbidden();
    }
    if !journal_has_note(&journal) {
        let msg = i18n::t(&ctx.user.locale, "issue.error.note_deleted");
        return err_page(&ctx.user, &ctx.csrf, 400, &msg);
    }
    let current = journal.comment.clone().unwrap_or_default();
    render_note_edit(&state, &ctx, &issue, journal.id, &current, &[], 200)
}

/// The note edit form, shared by the fresh page and the validation
/// failure re-render (submitted value restored, errors listed).
fn render_note_edit(
    state: &AppState,
    ctx: &Ctx,
    issue: &Issue,
    journal_id: i64,
    value: &str,
    errors: &[FormError],
    status: u16,
) -> Response {
    let lang = &ctx.user.locale;
    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![
            (
                i18n::t(lang, "issue_list.title"),
                format!("/{}/issues", ctx.project.key),
            ),
            (
                format!("#{}", issue.number),
                format!("/{}/issues/{}", ctx.project.key, issue.number),
            ),
            (
                i18n::t(lang, "note_edit.page_title"),
                format!(
                    "/{}/issues/{}/comments/{}/edit",
                    ctx.project.key, issue.number, journal_id
                ),
            ),
        ],
    );
    let sidebar = crate::web::project_sidebar(state, lang, &ctx.project, &ctx.role, "issues");
    let body = format!(
        "{crumbs}<h1>{heading}</h1>{summary}\
         <form method=\"post\" action=\"/{key}/issues/{num}/comments/{jid}/update\">{csrf}\
         <p><label>{comment_label}<br><textarea id=\"field-comment\" name=\"comment\" rows=\"8\" cols=\"70\">{value}</textarea></label>{comment_err}</p>\
         <p><button type=\"submit\" class=\"btn-primary\">{update_label}</button></p></form>",
        heading = i18n::tf(
            lang,
            "note_edit.title",
            &[("number", &issue.number.to_string())]
        ),
        summary = error_summary(lang, errors),
        key = esc(&ctx.project.key),
        num = issue.number,
        jid = journal_id,
        csrf = csrf_field(&ctx.csrf),
        comment_label = i18n::t(lang, "common.comment"),
        value = esc(value),
        comment_err = field_error(errors, "comment"),
        update_label = i18n::t(lang, "common.update"),
        crumbs = crumbs,
    );
    let title = i18n::t(lang, "note_edit.page_title");
    let mut resp = web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar);
    resp.status = status;
    resp
}

pub async fn edit_issue_comment_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let journal = match load_journal(&state, &ctx, &req, &issue) {
        Ok(j) => j,
        Err(r) => return r,
    };
    if !can_manage_journal(&ctx, &journal) {
        return web::forbidden();
    }
    if !journal_has_note(&journal) {
        let msg = i18n::t(&ctx.user.locale, "issue.error.note_deleted");
        return err_page(&ctx.user, &ctx.csrf, 400, &msg);
    }
    let text = field(&form, "comment");
    let text = text.trim();
    if text.is_empty() {
        let errors = vec![FormError::field(
            "comment",
            i18n::t(&ctx.user.locale, "issue.error.comment_required"),
        )];
        return render_note_edit(&state, &ctx, &issue, journal.id, "", &errors, 400);
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::update_journal_note(&conn, journal.id, text);
    }
    web::redirect(&format!("/{}/issues/{}", ctx.project.key, issue.number))
}

pub async fn delete_issue_comment_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let issue = match load_issue(&state, &ctx, &req) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let journal = match load_journal(&state, &ctx, &req, &issue) {
        Ok(j) => j,
        Err(r) => return r,
    };
    if !can_manage_journal(&ctx, &journal) {
        return web::forbidden();
    }
    let deleted = {
        let conn = state.db.lock().unwrap();
        let record = note_deleted_record(&conn, &ctx, &journal);
        db::delete_journal_note(&conn, &journal, &record).unwrap_or(false)
    };
    if !deleted {
        // Already a tombstone: there is no note left to delete.
        let msg = i18n::t(&ctx.user.locale, "issue.error.note_deleted");
        return err_page(&ctx.user, &ctx.csrf, 400, &msg);
    }
    web::redirect(&format!("/{}/issues/{}", ctx.project.key, issue.number))
}

// ---------- time report (project level) ----------

pub async fn time_report_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let (by_issue, by_user, by_month) = {
        let conn = state.db.lock().unwrap();
        (
            db::time_report_by_issue(&conn, ctx.project.id).unwrap_or_default(),
            db::time_report_by_user(&conn, ctx.project.id).unwrap_or_default(),
            db::time_report_by_month(&conn, ctx.project.id).unwrap_or_default(),
        )
    };
    let mut issue_rows = String::new();
    let mut total_est = 0.0f64;
    let mut total_spent = 0.0f64;
    for (number, subject, est, spent) in &by_issue {
        total_est += est.unwrap_or(0.0);
        total_spent += spent;
        let diff = est.map(|e| format!("{}", fmt_hours(spent - e)));
        issue_rows.push_str(&format!(
            "<tr><td><a href=\"/{key}/issues/{number}\">#{number}</a></td><td>{subject}</td>\
             <td class=\"num\">{est}</td><td class=\"num\">{spent}</td><td class=\"num\">{diff}</td></tr>",
            key = esc(&ctx.project.key),
            number = number,
            subject = esc(subject),
            est = est.map(|h| fmt_hours(h)).unwrap_or_else(|| "－".to_string()),
            spent = fmt_hours(*spent),
            diff = diff.unwrap_or_else(|| "－".to_string())
        ));
    }
    let mut user_rows = String::new();
    for (login, display, total, count) in &by_user {
        user_rows.push_str(&format!(
            "<tr><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            esc(&web::user_label_text(display, login)),
            fmt_hours(*total),
            count
        ));
    }
    let mut month_rows = String::new();
    for (ym, total) in &by_month {
        month_rows.push_str(&format!(
            "<tr><td>{}</td><td class=\"num\">{}</td></tr>",
            esc(ym),
            fmt_hours(*total)
        ));
    }
    let lang = &ctx.user.locale;
    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![(
            i18n::t(lang, "report.page_title"),
            format!("/{}/time_entries", ctx.project.key),
        )],
    );
    let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "time");
    let body = format!(
        "{crumbs}<h1>{heading}</h1>\
         <p><a href=\"/{key}/time_entries/sheet\">{sheet_link}</a></p>\
         <h2>{by_issue}</h2>\
         <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>#</th><th>{subject_label}</th><th class=\"num\">{est_label}</th><th class=\"num\">{spent_label}</th><th class=\"num\">{diff_label}</th></tr>{issue_rows}\
         <tr><th colspan=\"2\">{total_label}</th><th class=\"num\">{total_est}</th><th class=\"num\">{total_spent}</th><th></th></tr></table></div>\
         <h2>{by_member}</h2>\
         <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{member_label}</th><th class=\"num\">{spent_label}</th><th class=\"num\">{count_label}</th></tr>{user_rows}</table></div>\
         <h2>{by_month}</h2>\
         <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{month_label}</th><th class=\"num\">{spent_label}</th></tr>{month_rows}</table></div>",
        heading = i18n::tf(
            lang,
            "report.heading",
            &[("project", &esc(&ctx.project.name))]
        ),
        by_issue = i18n::t(lang, "report.by_issue"),
        key = esc(&ctx.project.key),
        sheet_link = i18n::t(lang, "sheet.link_from_report"),
        subject_label = i18n::t(lang, "common.subject"),
        est_label = i18n::t(lang, "issue.col.estimated"),
        spent_label = i18n::t(lang, "issue.col.spent"),
        diff_label = i18n::t(lang, "report.col.diff"),
        issue_rows = issue_rows,
        total_label = i18n::t(lang, "time.total"),
        total_est = fmt_hours(total_est),
        total_spent = fmt_hours(total_spent),
        by_member = i18n::t(lang, "report.by_member"),
        member_label = i18n::t(lang, "report.col.member"),
        count_label = i18n::t(lang, "report.col.count"),
        user_rows = user_rows,
        by_month = i18n::t(lang, "report.by_month"),
        month_label = i18n::t(lang, "report.col.month"),
        month_rows = month_rows,
        crumbs = crumbs,
    );
    let title = i18n::t(lang, "report.page_title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

// ---------- monthly timesheet ----------
//
// Read-only month grid in the shape of the Redmine work-time
// plugin's main screen: one row per member, one column per day of
// the month, hours in the cells, row and column totals. Entry
// creation stays on the issue detail page; this page only reads.
//
// The monthly grid follows the plugin layout: a two-row
// header (day numbers over weekday names), weekend / holiday /
// today column colouring (holidays come from the site-wide
// `holidays` table, see holidays.rs), a holiday legend, and a
// second grid with one row per issue (the plugin's monthly table
// shape), summed over all members.

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Weekday of a calendar date: 0 = Sunday .. 6 = Saturday
/// (days-from-civil; 1970-01-01 was a Thursday).
fn weekday(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    (days + 4).rem_euclid(7)
}

/// Shift a "YYYY-MM" month by `delta` months.
fn shift_month(ym: &str, delta: i64) -> String {
    let year: i64 = ym.get(0..4).and_then(|s| s.parse().ok()).unwrap_or(1970);
    let month: i64 = ym.get(5..7).and_then(|s| s.parse().ok()).unwrap_or(1);
    let total = year * 12 + (month - 1) + delta;
    format!("{:04}-{:02}", total.div_euclid(12), total.rem_euclid(12) + 1)
}

/// Parse and validate a "YYYY-MM" month parameter; falls back to
/// the current month when missing or malformed.
fn parse_month(raw: Option<&str>) -> String {
    let today = today_local();
    let current = today.get(0..7).unwrap_or("1970-01").to_string();
    match raw {
        Some(ym)
            if ym.len() == 7
                && ym.as_bytes().get(4) == Some(&b'-')
                && ym
                    .get(5..7)
                    .and_then(|m| m.parse::<i64>().ok())
                    .map(|m| (1..=12).contains(&m))
                    .unwrap_or(false)
                && ym.get(0..4).map(|y| y.chars().all(|c| c.is_ascii_digit())).unwrap_or(false) =>
        {
            ym.to_string()
        }
        _ => current,
    }
}

pub async fn timesheet_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let ym = parse_month(req.query_get("month"));
    let year: i64 = ym.get(0..4).and_then(|s| s.parse().ok()).unwrap_or(1970);
    let month: i64 = ym.get(5..7).and_then(|s| s.parse().ok()).unwrap_or(1);
    let ndays = days_in_month(year, month);

    let entries = {
        let conn = state.db.lock().unwrap();
        db::time_entries_for_month(&conn, ctx.project.id, &ym).unwrap_or_default()
    };
    // Daily memos of this month: free-text notes keyed
    // by (user, date) — redmine_work_time's wt_daily_memos, filled
    // by the migration importer. Memos are not project-scoped, so
    // the sheet shows only the project's members' memos.
    let memos = {
        let conn = state.db.lock().unwrap();
        let member_ids: std::collections::HashSet<i64> =
            db::members_with_ids(&conn, ctx.project.id)
                .unwrap_or_default()
                .iter()
                .map(|(uid, _, _, _)| *uid)
                .collect();
        db::daily_memos_in_month(&conn, &ym)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| member_ids.contains(&m.user_id))
            .collect::<Vec<_>>()
    };
    // user_id -> display label (project members first; a member
    // removed after logging time still shows by id fallback).
    let mut names: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    {
        let conn = state.db.lock().unwrap();
        let label_ids = entries
            .iter()
            .map(|e| e.user_id)
            .chain(memos.iter().map(|m| m.user_id));
        for uid in label_ids {
            if !names.contains_key(&uid) {
                let label = db::user_by_id(&conn, uid)
                    .ok()
                    .flatten()
                    .map(|u| web::user_label_text(&u.display_name, &u.login))
                    .unwrap_or_else(|| format!("#{uid}"));
                names.insert(uid, label);
            }
        }
    }
    // cells[user][day] = hours; rows sorted by total descending.
    let mut cells: std::collections::HashMap<i64, std::collections::HashMap<i64, f64>> =
        std::collections::HashMap::new();
    let mut row_totals: std::collections::HashMap<i64, f64> = std::collections::HashMap::new();
    let mut col_totals: Vec<f64> = vec![0.0; (ndays + 1) as usize];
    for e in &entries {
        let day: i64 = e.spent_on.get(8..10).and_then(|s| s.parse().ok()).unwrap_or(0);
        if day < 1 || day > ndays {
            continue;
        }
        *cells.entry(e.user_id).or_default().entry(day).or_insert(0.0) += e.hours;
        *row_totals.entry(e.user_id).or_insert(0.0) += e.hours;
        col_totals[day as usize] += e.hours;
    }
    let mut user_ids: Vec<i64> = row_totals.keys().copied().collect();
    user_ids.sort_by(|a, b| {
        row_totals[b]
            .partial_cmp(&row_totals[a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| names[a].cmp(&names[b]))
    });
    let grand_total: f64 = row_totals.values().sum();

    // ---- day metadata: weekday names and weekend /
    // holiday / today column colouring, following the monthly
    // table of redmine_work_time (weekday-tinted columns, holidays
    // overriding the weekday tint, today highlighted).
    let holidays = {
        let conn = state.db.lock().unwrap();
        db::holidays_in_range(&conn, &format!("{ym}-01"), &format!("{ym}-{ndays:02}"))
            .unwrap_or_default()
    };
    let holiday_names: HashMap<String, String> = holidays
        .iter()
        .map(|h| (h.date.clone(), h.name.clone()))
        .collect();
    let weekday_names: Vec<String> = i18n::t(lang, "sheet.weekdays")
        .split(',')
        .map(|s| s.trim().to_string())
        .collect();
    let today = today_local();
    // Per-day CSS class suffix and holiday name, indexed by day - 1.
    let mut day_class: Vec<String> = Vec::new();
    let mut day_holiday: Vec<Option<String>> = Vec::new();
    for d in 1..=ndays {
        let date = format!("{ym}-{d:02}");
        let holiday = holiday_names.get(&date).cloned();
        let mut class = String::new();
        if holiday.is_some() {
            class.push_str(" hol");
        } else {
            match weekday(year, month, d) {
                0 => class.push_str(" sun"),
                6 => class.push_str(" sat"),
                _ => {}
            }
        }
        if date == today {
            class.push_str(" today");
        }
        day_class.push(class);
        day_holiday.push(holiday);
    }
    // Two-row header shared by both grids: day numbers (a holiday
    // carries its name as the title) over the weekday names.
    let header_rows = |label: &str| -> String {
        let mut h = format!("<tr><th rowspan=\"2\">{}</th>", esc(label));
        for d in 1..=ndays {
            let title = match &day_holiday[(d - 1) as usize] {
                Some(name) if !name.is_empty() => format!(" title=\"{}\"", esc(name)),
                _ => String::new(),
            };
            h.push_str(&format!(
                "<th class=\"num{}\"{title}>{d}</th>",
                day_class[(d - 1) as usize]
            ));
        }
        h.push_str(&format!(
            "<th class=\"num\" rowspan=\"2\">{}</th></tr><tr>",
            esc(&i18n::t(lang, "time.total"))
        ));
        for d in 1..=ndays {
            let wday = weekday(year, month, d) as usize;
            let wname = weekday_names.get(wday).map(|s| s.as_str()).unwrap_or("");
            h.push_str(&format!(
                "<th class=\"num wday{}\">{}</th>",
                day_class[(d - 1) as usize],
                esc(wname)
            ));
        }
        h.push_str("</tr>");
        h
    };
    // Daily-totals footer row, shared by both grids (the column
    // totals are the same whichever rows the grid shows).
    let totals_row = |grand: f64| -> String {
        let mut cells = String::new();
        for d in 1..=ndays {
            let cls = &day_class[(d - 1) as usize];
            let total = col_totals[d as usize];
            if total != 0.0 {
                cells.push_str(&format!("<td class=\"num{cls}\">{}</td>", fmt_hours(total)));
            } else {
                cells.push_str(&format!("<td class=\"num{cls}\"></td>"));
            }
        }
        format!(
            "<tr><th>{}</th>{}<th class=\"num\">{}</th></tr>",
            esc(&i18n::t(lang, "time.total")),
            cells,
            fmt_hours(grand)
        )
    };

    let mut rows = String::new();
    for uid in &user_ids {
        let mut tds = String::new();
        for d in 1..=ndays {
            let cls = &day_class[(d - 1) as usize];
            match cells.get(uid).and_then(|m| m.get(&d)) {
                Some(h) if *h != 0.0 => {
                    tds.push_str(&format!("<td class=\"num{cls}\">{}</td>", fmt_hours(*h)))
                }
                _ => tds.push_str(&format!("<td class=\"num{cls}\"></td>")),
            }
        }
        rows.push_str(&format!(
            "<tr><td>{}</td>{}<td class=\"num\">{}</td></tr>",
            esc(names.get(uid).map(|s| s.as_str()).unwrap_or("?")),
            tds,
            fmt_hours(row_totals.get(uid).copied().unwrap_or(0.0))
        ));
    }
    if user_ids.is_empty() {
        rows = format!(
            "<tr><td colspan=\"{}\">{}</td></tr>",
            ndays + 2,
            i18n::t(lang, "sheet.empty")
        );
    }

    // Legend of the month's holidays (dates + names), under the
    // member grid.
    let legend = if holidays.is_empty() {
        String::new()
    } else {
        let items: Vec<String> = holidays
            .iter()
            .map(|h| {
                let month_i: i64 =
                    h.date.get(5..7).and_then(|s| s.parse().ok()).unwrap_or(0);
                let day_i: i64 =
                    h.date.get(8..10).and_then(|s| s.parse().ok()).unwrap_or(0);
                if h.name.is_empty() {
                    format!("{month_i}/{day_i}")
                } else {
                    format!("{month_i}/{day_i} {}", esc(&h.name))
                }
            })
            .collect();
        format!(
            "<p class=\"sheet-legend\"><strong>{}</strong> {}</p>",
            i18n::t(lang, "sheet.holidays_heading"),
            items.join(" · ")
        )
    };

    // issue_id -> (number, subject), shared by the by-issue grid
    // and the entry details list below.
    let mut ilabels: HashMap<i64, (i64, String)> = HashMap::new();
    {
        let conn = state.db.lock().unwrap();
        let issue_ids: std::collections::HashSet<i64> =
            entries.iter().map(|e| e.issue_id).collect();
        for iid in issue_ids {
            if let Ok(Some(issue)) = db::issue_by_id(&conn, iid) {
                ilabels.insert(iid, (issue.number, issue.subject));
            }
        }
    }

    // ---- by-issue grid: the plugin's monthly table has
    // one row per issue; here the values are summed over all
    // members of the project.
    let mut issue_section = String::new();
    if !entries.is_empty() {
        let mut icells: HashMap<i64, HashMap<i64, f64>> = HashMap::new();
        let mut itotals: HashMap<i64, f64> = HashMap::new();
        for e in &entries {
            let day: i64 = e.spent_on.get(8..10).and_then(|s| s.parse().ok()).unwrap_or(0);
            if day < 1 || day > ndays {
                continue;
            }
            *icells.entry(e.issue_id).or_default().entry(day).or_insert(0.0) += e.hours;
            *itotals.entry(e.issue_id).or_insert(0.0) += e.hours;
        }
        let mut iids: Vec<i64> = itotals.keys().copied().collect();
        iids.sort_by(|a, b| {
            itotals[b]
                .partial_cmp(&itotals[a])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    ilabels
                        .get(a)
                        .map(|v| v.0)
                        .unwrap_or(0)
                        .cmp(&ilabels.get(b).map(|v| v.0).unwrap_or(0))
                })
        });
        let mut irows = String::new();
        for iid in &iids {
            let (number, subject) =
                ilabels.get(iid).cloned().unwrap_or((0, String::new()));
            let mut tds = String::new();
            for d in 1..=ndays {
                let cls = &day_class[(d - 1) as usize];
                match icells.get(iid).and_then(|m| m.get(&d)) {
                    Some(h) if *h != 0.0 => {
                        tds.push_str(&format!("<td class=\"num{cls}\">{}</td>", fmt_hours(*h)))
                    }
                    _ => tds.push_str(&format!("<td class=\"num{cls}\"></td>")),
                }
            }
            irows.push_str(&format!(
                "<tr><td><a href=\"/{key}/issues/{number}\">#{number}</a> {subject}</td>{tds}<td class=\"num\">{total}</td></tr>",
                key = esc(&ctx.project.key),
                number = number,
                subject = esc(&subject),
                tds = tds,
                total = fmt_hours(itotals.get(iid).copied().unwrap_or(0.0)),
            ));
        }
        issue_section = format!(
            "<h2>{heading}</h2>\
             <div class=\"tbl-wrap\"><table class=\"list sheet\">{header}{irows}{totals}</table></div>",
            heading = i18n::t(lang, "sheet.by_issue"),
            header = header_rows(&i18n::t(lang, "sheet.issue_col")),
            irows = irows,
            totals = totals_row(grand_total),
        );
    }

    // ---- entry details: one row per time entry, with
    // the entry's comment (the "memo" of the entry, in the user's
    // words) visible — the plugin's daily view lists the day's
    // entries with their comments the same way. `entries` comes
    // sorted by (date, user, id) from time_entries_for_month.
    let mut details_section = String::new();
    if !entries.is_empty() {
        let mut erows = String::new();
        for e in &entries {
            let (number, subject) =
                ilabels.get(&e.issue_id).cloned().unwrap_or((0, String::new()));
            erows.push_str(&format!(
                "<tr><td>{date}</td><td>{member}</td>\
                 <td><a href=\"/{key}/issues/{number}\">#{number}</a> {subject}</td>\
                 <td class=\"num\">{hours}</td><td>{activity}</td><td>{memo}</td></tr>",
                date = esc(&e.spent_on),
                member = esc(names.get(&e.user_id).map(|s| s.as_str()).unwrap_or("?")),
                key = esc(&ctx.project.key),
                number = number,
                subject = esc(&subject),
                hours = fmt_hours(e.hours),
                activity = esc(&e.activity),
                memo = esc(&e.comment),
            ));
        }
        details_section = format!(
            "<h2>{heading}</h2>\
             <div class=\"tbl-wrap\"><table class=\"list\">\
             <tr><th>{date}</th><th>{member}</th><th>{issue}</th>\
             <th class=\"num\">{hours}</th><th>{activity}</th><th>{memo}</th></tr>\
             {erows}</table></div>",
            heading = i18n::t(lang, "sheet.details"),
            date = i18n::t(lang, "common.date"),
            member = i18n::t(lang, "report.col.member"),
            issue = i18n::t(lang, "sheet.issue_col"),
            hours = i18n::t(lang, "common.hours"),
            activity = i18n::t(lang, "common.activity"),
            memo = i18n::t(lang, "sheet.col.memo"),
            erows = erows,
        );
    }

    // ---- daily memos: the members' free-text notes
    // for the month, when any were imported.
    let mut memos_section = String::new();
    if !memos.is_empty() {
        let mut mrows = String::new();
        for m in &memos {
            mrows.push_str(&format!(
                "<tr><td>{date}</td><td>{member}</td><td>{memo}</td></tr>",
                date = esc(&m.date),
                member = esc(names.get(&m.user_id).map(|s| s.as_str()).unwrap_or("?")),
                memo = esc(&m.memo),
            ));
        }
        memos_section = format!(
            "<h2>{heading}</h2>\
             <div class=\"tbl-wrap\"><table class=\"list\">\
             <tr><th>{date}</th><th>{member}</th><th>{memo}</th></tr>\
             {mrows}</table></div>",
            heading = i18n::t(lang, "sheet.daily_memos"),
            date = i18n::t(lang, "common.date"),
            member = i18n::t(lang, "report.col.member"),
            memo = i18n::t(lang, "sheet.col.memo"),
            mrows = mrows,
        );
    }

    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![
            (
                i18n::t(lang, "report.page_title"),
                format!("/{}/time_entries", ctx.project.key),
            ),
            (i18n::t(lang, "sheet.title").to_string(), format!("/{}/time_entries/sheet?month={}", ctx.project.key, ym)),
        ],
    );
    let sidebar = crate::web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "time");
    let body = format!(
        "{crumbs}<h1>{heading}</h1>\
         <p class=\"sheet-nav\"><a href=\"/{key}/time_entries/sheet?month={prev}\">{prev_label}</a> \
         <strong>{ym}</strong> \
         <a href=\"/{key}/time_entries/sheet?month={next}\">{next_label}</a> · \
         <a href=\"/{key}/time_entries\">{report_link}</a> · \
         <a href=\"/{key}/time_entries/sheet.csv?month={ym}\">{csv_label}</a></p>\
         <div class=\"tbl-wrap\"><table class=\"list sheet\">\
         {header}{rows}{totals}</table></div>{legend}{issue_section}{details_section}{memos_section}",
        crumbs = crumbs,
        heading = i18n::tf(lang, "sheet.heading", &[("month", &ym)]),
        key = esc(&ctx.project.key),
        prev = shift_month(&ym, -1),
        prev_label = i18n::t(lang, "sheet.prev_month"),
        ym = esc(&ym),
        next = shift_month(&ym, 1),
        next_label = i18n::t(lang, "sheet.next_month"),
        report_link = i18n::t(lang, "sheet.back_to_report"),
        csv_label = i18n::t(lang, "sheet.csv_download"),
        header = header_rows(&i18n::t(lang, "report.col.member")),
        rows = rows,
        totals = totals_row(grand_total),
        legend = legend,
        issue_section = issue_section,
        details_section = details_section,
        memos_section = memos_section,
    );
    let title = i18n::t(lang, "sheet.title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

// ---------- timesheet CSV download ----------
//
// The same month as the sheet page, as one CSV file: the
// member x day grid, the by-issue grid (both with totals), then
// the entry details (with comments) and the daily memos — the
// plugin's two CSV shapes (table format / list format) in one
// file. UTF-8 with a BOM so Excel shows the Japanese labels
// correctly. Access is the sheet's own: `load` restricts the
// project to its members, so non-members get the same 404 as
// for the page.

/// One CSV field, quoted when it contains a comma, a quote or a
/// newline (embedded quotes are doubled).
fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn csv_line(cells: &[String]) -> String {
    cells
        .iter()
        .map(|c| csv_field(c))
        .collect::<Vec<_>>()
        .join(",")
}

pub async fn timesheet_csv(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let ym = parse_month(req.query_get("month"));
    let year: i64 = ym.get(0..4).and_then(|s| s.parse().ok()).unwrap_or(1970);
    let month: i64 = ym.get(5..7).and_then(|s| s.parse().ok()).unwrap_or(1);
    let ndays = days_in_month(year, month);

    let (entries, memos, names, ilabels) = {
        let conn = state.db.lock().unwrap();
        let entries =
            db::time_entries_for_month(&conn, ctx.project.id, &ym).unwrap_or_default();
        let member_ids: std::collections::HashSet<i64> =
            db::members_with_ids(&conn, ctx.project.id)
                .unwrap_or_default()
                .iter()
                .map(|(uid, _, _, _)| *uid)
                .collect();
        let memos = db::daily_memos_in_month(&conn, &ym)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| member_ids.contains(&m.user_id))
            .collect::<Vec<_>>();
        let mut names: HashMap<i64, String> = HashMap::new();
        let label_ids = entries
            .iter()
            .map(|e| e.user_id)
            .chain(memos.iter().map(|m| m.user_id));
        for uid in label_ids {
            if !names.contains_key(&uid) {
                let label = db::user_by_id(&conn, uid)
                    .ok()
                    .flatten()
                    .map(|u| web::user_label_text(&u.display_name, &u.login))
                    .unwrap_or_else(|| format!("#{uid}"));
                names.insert(uid, label);
            }
        }
        let mut ilabels: HashMap<i64, (i64, String)> = HashMap::new();
        let issue_ids: std::collections::HashSet<i64> =
            entries.iter().map(|e| e.issue_id).collect();
        for iid in issue_ids {
            if let Ok(Some(issue)) = db::issue_by_id(&conn, iid) {
                ilabels.insert(iid, (issue.number, issue.subject));
            }
        }
        (entries, memos, names, ilabels)
    };

    // Aggregations, mirroring the sheet page.
    let mut cells: HashMap<i64, HashMap<i64, f64>> = HashMap::new();
    let mut row_totals: HashMap<i64, f64> = HashMap::new();
    let mut icells: HashMap<i64, HashMap<i64, f64>> = HashMap::new();
    let mut itotals: HashMap<i64, f64> = HashMap::new();
    let mut col_totals: Vec<f64> = vec![0.0; (ndays + 1) as usize];
    for e in &entries {
        let day: i64 = e.spent_on.get(8..10).and_then(|s| s.parse().ok()).unwrap_or(0);
        if day < 1 || day > ndays {
            continue;
        }
        *cells.entry(e.user_id).or_default().entry(day).or_insert(0.0) += e.hours;
        *row_totals.entry(e.user_id).or_insert(0.0) += e.hours;
        *icells.entry(e.issue_id).or_default().entry(day).or_insert(0.0) += e.hours;
        *itotals.entry(e.issue_id).or_insert(0.0) += e.hours;
        col_totals[day as usize] += e.hours;
    }
    let grand_total: f64 = row_totals.values().sum();
    let mut user_ids: Vec<i64> = row_totals.keys().copied().collect();
    user_ids.sort_by(|a, b| {
        row_totals[b]
            .partial_cmp(&row_totals[a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| names[a].cmp(&names[b]))
    });
    let mut iids: Vec<i64> = itotals.keys().copied().collect();
    iids.sort_by(|a, b| {
        itotals[b]
            .partial_cmp(&itotals[a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                ilabels
                    .get(a)
                    .map(|v| v.0)
                    .unwrap_or(0)
                    .cmp(&ilabels.get(b).map(|v| v.0).unwrap_or(0))
            })
    });

    let total_label = i18n::t(lang, "time.total");
    let day_header = |label: &str| -> Vec<String> {
        let mut v = vec![label.to_string()];
        for d in 1..=ndays {
            v.push(d.to_string());
        }
        v.push(total_label.clone());
        v
    };
    let grid_rows = |grid: &HashMap<i64, HashMap<i64, f64>>,
                     totals: &HashMap<i64, f64>,
                     order: &[i64],
                     label_of: &dyn Fn(i64) -> String|
     -> Vec<String> {
        let mut lines = Vec::new();
        for id in order {
            let mut row = vec![label_of(*id)];
            for d in 1..=ndays {
                match grid.get(id).and_then(|m| m.get(&d)) {
                    Some(h) if *h != 0.0 => row.push(fmt_hours(*h)),
                    _ => row.push(String::new()),
                }
            }
            row.push(fmt_hours(totals.get(id).copied().unwrap_or(0.0)));
            lines.push(csv_line(&row));
        }
        let mut trow = vec![total_label.clone()];
        for d in 1..=ndays {
            let t = col_totals[d as usize];
            trow.push(if t != 0.0 { fmt_hours(t) } else { String::new() });
        }
        trow.push(fmt_hours(grand_total));
        lines.push(csv_line(&trow));
        lines
    };

    let mut lines: Vec<String> = Vec::new();
    // Section 1: member x day grid.
    lines.push(csv_line(&[i18n::t(lang, "report.by_member")]));
    lines.push(csv_line(&day_header(&i18n::t(lang, "report.col.member"))));
    lines.extend(grid_rows(&cells, &row_totals, &user_ids, &|uid| {
        names.get(&uid).cloned().unwrap_or_else(|| format!("#{uid}"))
    }));
    // Section 2: issue x day grid.
    lines.push(String::new());
    lines.push(csv_line(&[i18n::t(lang, "sheet.by_issue")]));
    lines.push(csv_line(&day_header(&i18n::t(lang, "sheet.issue_col"))));
    lines.extend(grid_rows(&icells, &itotals, &iids, &|iid| {
        let (number, subject) = ilabels.get(&iid).cloned().unwrap_or((0, String::new()));
        format!("#{number} {subject}")
    }));
    // Section 3: entry details (the list format), comments included.
    lines.push(String::new());
    lines.push(csv_line(&[i18n::t(lang, "sheet.details")]));
    lines.push(csv_line(&[
        i18n::t(lang, "common.date"),
        i18n::t(lang, "report.col.member"),
        i18n::t(lang, "sheet.issue_col"),
        i18n::t(lang, "common.subject"),
        i18n::t(lang, "common.hours"),
        i18n::t(lang, "common.activity"),
        i18n::t(lang, "sheet.col.memo"),
    ]));
    for e in &entries {
        let (number, subject) =
            ilabels.get(&e.issue_id).cloned().unwrap_or((0, String::new()));
        lines.push(csv_line(&[
            e.spent_on.clone(),
            names.get(&e.user_id).cloned().unwrap_or_else(|| format!("#{}", e.user_id)),
            format!("#{number}"),
            subject,
            fmt_hours(e.hours),
            e.activity.clone(),
            e.comment.clone(),
        ]));
    }
    // Section 4: daily memos, when any.
    if !memos.is_empty() {
        lines.push(String::new());
        lines.push(csv_line(&[i18n::t(lang, "sheet.daily_memos")]));
        lines.push(csv_line(&[
            i18n::t(lang, "common.date"),
            i18n::t(lang, "report.col.member"),
            i18n::t(lang, "sheet.col.memo"),
        ]));
        for m in &memos {
            lines.push(csv_line(&[
                m.date.clone(),
                names.get(&m.user_id).cloned().unwrap_or_else(|| format!("#{}", m.user_id)),
                m.memo.clone(),
            ]));
        }
    }

    let mut out = String::from("\u{feff}");
    out.push_str(&lines.join("\r\n"));
    out.push_str("\r\n");
    let mut resp = Response::bytes(200, "text/csv; charset=utf-8", out.into_bytes());
    resp.headers.set(
        "content-disposition",
        &format!(
            "attachment; filename=\"{}-timesheet-{}.csv\"",
            ctx.project.key, ym
        ),
    );
    resp
}
