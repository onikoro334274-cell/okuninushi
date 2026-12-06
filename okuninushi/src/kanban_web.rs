//! Kanban board UI (DESIGN.md section 5.5).
//!
//! One column per issue status; cards can be dragged between columns
//! (a tiny hand-rolled HTML5 drag-and-drop script posts to the move
//! endpoint). The server re-validates the transition against the
//! seeded workflow, so a drop onto a column the workflow forbids is
//! rejected and the page reloads with the card back in place.
//!
//! Also provides the cross-project "my issues" board at /my/board and
//! the per-project WIP limit (one shared limit for all columns).

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::db::{self, Issue, IssueStatus, Project, User};
use crate::i18n;
use crate::web::{self, csrf_field, esc, field};
use crate::AppState;

// ---------- shared helpers ----------

/// "YYYY-MM-DD" for today in the current display time zone;
/// due dates are calendar dates, so the overdue
/// comparison uses the viewer's local today.
fn today_local() -> String {
    crate::tz::today_string()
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

fn can_write(role: &str) -> bool {
    role == "admin" || role == "developer"
}

struct Card {
    project_key: String,
    issue: Issue,
    assignee_label: String,
    overdue: bool,
}

// Board styles (.kb-*) live in the shared external stylesheet
// (/assets/app.css, assets.rs) — no <style> block here.

/// The board's drag-and-drop script, served as an external file at
/// `/assets/kanban.js` (see kanban_js_asset). It used to be inlined
/// into the page, but the CSP (`default-src 'self'`, no
/// 'unsafe-inline' for scripts) blocks inline scripts in real
/// browsers, so the board rendered but dragging silently did nothing.
/// Serving it same-origin keeps the policy unchanged — no CSP
/// relaxation was needed.
const BOARD_JS: &str = "\
(function(){\
var csrfEl=document.getElementById('kb-csrf');\
var csrf=csrfEl?csrfEl.value:'';\
var dragging=null;\
function refresh(){\
document.querySelectorAll('.kb-col').forEach(function(col){\
var n=col.querySelectorAll('.kb-card').length;\
var el=col.querySelector('.kb-count');\
if(el){el.textContent=n;}\
var limit=parseInt(col.getAttribute('data-limit')||'0',10);\
col.classList.toggle('kb-warn',limit>0&&n>limit);\
});}\
document.querySelectorAll('.kb-card').forEach(function(card){\
card.addEventListener('dragstart',function(e){\
dragging=card;\
e.dataTransfer.setData('text/plain',card.getAttribute('data-project')+'/'+card.getAttribute('data-number'));\
e.dataTransfer.effectAllowed='move';\
});\
card.addEventListener('dragend',function(){dragging=null;});\
});\
document.querySelectorAll('.kb-col').forEach(function(col){\
col.addEventListener('dragover',function(e){e.preventDefault();col.classList.add('kb-over');});\
col.addEventListener('dragleave',function(){col.classList.remove('kb-over');});\
col.addEventListener('drop',function(e){\
e.preventDefault();\
col.classList.remove('kb-over');\
if(!dragging){return;}\
var status=col.getAttribute('data-status');\
if(dragging.getAttribute('data-status')===status){return;}\
var card=dragging;\
var body=new URLSearchParams();\
body.set('csrf_token',csrf);\
body.set('to_status_id',status);\
fetch('/'+card.getAttribute('data-project')+'/issues/'+card.getAttribute('data-number')+'/move',\
{method:'POST',headers:{'Content-Type':'application/x-www-form-urlencoded'},body:body.toString()})\
.then(function(r){\
if(r.ok){col.querySelector('.kb-cards').appendChild(card);card.setAttribute('data-status',status);refresh();}\
else{location.reload();}\
}).catch(function(){location.reload();});\
});\
});\
})();\
";

/// GET /assets/kanban.js — the board script as a static asset. The
/// script carries no secrets (the CSRF token is read from the page's
/// hidden field at runtime), so it is served without authentication,
/// like any static file.
pub async fn kanban_js_asset(_state: AppState, _req: Request) -> Response {
    Response::bytes(200, "text/javascript; charset=utf-8", BOARD_JS.as_bytes().to_vec())
}

fn render_board(
    lang: &str,
    statuses: &[IssueStatus],
    cards: &[Card],
    wip_limit: i64,
    show_project: bool,
) -> String {
    let today = today_local();
    let mut cols = String::new();
    for st in statuses {
        let col_cards: Vec<&Card> = cards.iter().filter(|c| c.issue.status_id == st.id).collect();
        let over = wip_limit > 0 && col_cards.len() as i64 > wip_limit;
        let limit_note = if wip_limit > 0 {
            format!(" / {}", wip_limit)
        } else {
            String::new()
        };
        let mut cards_html = String::new();
        for c in &col_cards {
            let i = &c.issue;
            let proj_badge = if show_project {
                format!(
                    "<span class=\"kb-meta\">{}</span> ",
                    esc(&c.project_key)
                )
            } else {
                String::new()
            };
            let due = match &i.due_date {
                Some(d) => {
                    let label = i18n::tf(lang, "board.card.due", &[("date", d)]);
                    if c.overdue || (!st.is_closed && d.as_str() < today.as_str()) {
                        format!("<br><span class=\"err\">{}</span>", esc(&label))
                    } else {
                        format!("<br><span class=\"kb-meta\">{}</span>", esc(&label))
                    }
                }
                None => String::new(),
            };
            cards_html.push_str(&format!(
                "<div class=\"kb-card\" draggable=\"true\" data-project=\"{}\" data-number=\"{}\" data-status=\"{}\">\
                 {}<a href=\"/{}/issues/{}\"><strong>#{}</strong> {}</a>\
                 <div class=\"kb-meta\">{} · {}{}</div></div>",
                esc(&c.project_key),
                i.number,
                i.status_id,
                proj_badge,
                esc(&c.project_key),
                i.number,
                i.number,
                esc(&i.subject),
                esc(&c.assignee_label),
                // Priority as the same badge the issue list uses
                // (Primer label), not plain meta text.
                format!(
                    "<span class=\"badge pri-{}\">{}</span>",
                    i.priority,
                    i18n::priority(lang, i.priority)
                ),
                due
            ));
        }
        if cards_html.is_empty() {
            cards_html = format!(
                "<p class=\"kb-meta\">{}</p>",
                i18n::t(lang, "board.empty_column")
            );
        }
        cols.push_str(&format!(
            "<section class=\"kb-col{}\" data-status=\"{}\" data-limit=\"{}\">\
             <div class=\"kb-col-head\">{} (<span class=\"kb-count\">{}</span>{}) \
             <span class=\"kb-over-label\">{}</span></div>\
             <div class=\"kb-cards\">{}</div></section>",
            if over { " kb-warn" } else { "" },
            st.id,
            wip_limit,
            esc(&st.name),
            col_cards.len(),
            limit_note,
            i18n::t(lang, "board.wip.over"),
            cards_html
        ));
    }
    format!(
        "<div class=\"kb-board\">{cols}</div>\
         <script src=\"/assets/kanban.js\" defer></script>"
    )
}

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

/// Visible row count of a multi-select filter control.
fn multi_size(count: usize) -> usize {
    count.clamp(2, 6)
}

fn filter_from(req: &Request, with_assignee: bool) -> db::IssueFilter {
    db::IssueFilter {
        status_ids: Vec::new(),
        tracker_ids: parse_id_list(req.query_all("tracker").into_iter()),
        assignee_ids: if with_assignee {
            parse_id_list(req.query_all("assignee").into_iter())
        } else {
            Vec::new()
        },
        priorities: parse_id_list(req.query_all("priority").into_iter()),
    }
}

fn filter_form(
    lang: &str,
    action: &str,
    filter: &db::IssueFilter,
    trackers: &[db::Tracker],
    members: Option<&[(i64, String, String, String)]>,
) -> String {
    let mut tracker_opts = String::new();
    for t in trackers {
        let sel = if filter.tracker_ids.contains(&t.id) { " selected" } else { "" };
        tracker_opts.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            t.id,
            sel,
            esc(&t.name)
        ));
    }
    let mut assignee_html = String::new();
    if let Some(members) = members {
        let mut opts = String::new();
        for (uid, login, display, _r) in members {
            let sel = if filter.assignee_ids.contains(uid) { " selected" } else { "" };
            opts.push_str(&format!(
                "<option value=\"{}\"{}>{}</option>",
                uid,
                sel,
                esc(&web::user_label_text(display, login))
            ));
        }
        assignee_html = format!(
            "<label>{} <select name=\"assignee\" multiple size=\"{}\">{}</select></label> ",
            i18n::t(lang, "common.assignee"),
            multi_size(members.len()),
            opts
        );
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
    format!(
        "<form method=\"get\" class=\"filters\" action=\"{}\">{}<label>{} <select name=\"tracker\" multiple size=\"{}\">{}</select></label> \
         <label>{} <select name=\"priority\" multiple size=\"4\">{}</select></label> \
         <button type=\"submit\">{}</button></form>",
        esc(action),
        assignee_html,
        i18n::t(lang, "common.tracker"),
        multi_size(trackers.len()),
        tracker_opts,
        i18n::t(lang, "common.priority"),
        priority_opts,
        i18n::t(lang, "common.filter")
    )
}

// ---------- project board ----------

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

pub async fn board_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let filter = filter_from(&req, true);
    let (issues, statuses, trackers, members) = {
        let conn = state.db.lock().unwrap();
        (
            db::list_issues(&conn, ctx.project.id, &filter).unwrap_or_default(),
            db::list_statuses(&conn).unwrap_or_default(),
            db::list_trackers(&conn).unwrap_or_default(),
            db::members_with_ids(&conn, ctx.project.id).unwrap_or_default(),
        )
    };
    let conn = state.db.lock().unwrap();
    let cards: Vec<Card> = issues
        .iter()
        .map(|i| Card {
            project_key: ctx.project.key.clone(),
            assignee_label: user_label(&conn, i.assignee_id),
            overdue: false,
            issue: i.clone(),
        })
        .collect();
    drop(conn);
    let filter_html = filter_form(
        &lang,
        &format!("/{}/board", ctx.project.key),
        &filter,
        &trackers,
        Some(&members),
    );
    let wip_form = if ctx.role == "admin" {
        format!(
            "<form method=\"post\" action=\"/{}/board/wip\">{}\
             <p><label>{} <input name=\"wip_limit\" type=\"number\" min=\"0\" value=\"{}\" size=\"4\"></label> \
             <button type=\"submit\">{}</button></p></form>",
            esc(&ctx.project.key),
            csrf_field(&ctx.csrf),
            i18n::t(&lang, "board.wip.label"),
            ctx.project.wip_limit,
            i18n::t(&lang, "board.wip.save")
        )
    } else {
        String::new()
    };
    let board = render_board(&lang, &statuses, &cards, ctx.project.wip_limit, false);
    let crumbs = crate::web::project_crumbs(
        &lang,
        &ctx.project,
        vec![(
            i18n::t(&lang, "board.title"),
            format!("/{}/board", ctx.project.key),
        )],
    );
    let sidebar = crate::web::project_sidebar(&state, &lang, &ctx.project, &ctx.role, "board");
    let body = format!(
        "{}<h1>{}</h1>{}{}\
         <input type=\"hidden\" id=\"kb-csrf\" value=\"{}\">{}",
        crumbs,
        esc(&i18n::tf(
            &lang,
            "board.heading",
            &[("project", &esc(&ctx.project.name))]
        )),
        filter_html,
        wip_form,
        esc(&ctx.csrf),
        board
    );
    let title = i18n::t(&lang, "board.title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

pub async fn set_wip_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if ctx.role != "admin" {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let limit: i64 = field(&form, "wip_limit").trim().parse().unwrap_or(0);
    let limit = limit.clamp(0, 10_000);
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_project_wip_limit(&conn, ctx.project.id, limit);
    }
    web::redirect(&format!("/{}/board", ctx.project.key))
}

// ---------- card move (shared by both boards) ----------

pub async fn move_issue_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return Response::text(403, "forbidden");
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return Response::text(403, "forbidden");
    }
    let number: i64 = match req.param("number").unwrap_or("").parse() {
        Ok(n) => n,
        Err(_) => return Response::text(404, "not found"),
    };
    let to_status_id: i64 = match field(&form, "to_status_id").parse() {
        Ok(v) => v,
        Err(_) => {
            return Response::text(
                400,
                &i18n::t(&ctx.user.locale, "issue.error.status_invalid"),
            )
        }
    };
    let conn = state.db.lock().unwrap();
    let issue = match db::issue_by_number(&conn, ctx.project.id, number) {
        Ok(Some(i)) => i,
        _ => return Response::text(404, "not found"),
    };
    if to_status_id == issue.status_id {
        return Response::text(200, "ok");
    }
    // Workflow enforcement, same rule as the issue edit form.
    if !db::can_transition(&conn, issue.tracker_id, issue.status_id, to_status_id)
        .unwrap_or(false)
    {
        return Response::text(
            400,
            &i18n::t(&ctx.user.locale, "issue.error.transition"),
        );
    }
    let status_name = |id: i64| {
        db::status_by_id(&conn, id)
            .ok()
            .flatten()
            .map(|s| s.name)
            .unwrap_or_default()
    };
    let details = format!(
        "ステータス: {} → {}",
        status_name(issue.status_id),
        status_name(to_status_id)
    );
    let _ = db::set_issue_status(&conn, issue.id, to_status_id);
    let _ = db::add_journal(&conn, issue.id, ctx.user.id, None, &details);
    // Notifications: the assignee hears about the move.
    {
        let mut after = issue.clone();
        after.status_id = to_status_id;
        crate::kotoshironushi::issue_changed(&state, &conn, &issue, &after, &ctx.user);
    }
    crate::sarutahiko::emit(
        crate::sarutahiko::Event::issue(
            "issue.updated",
            ctx.project.id,
            ctx.user.id,
            issue.id,
        )
        .with_changes(details),
    );
    crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::issue(
        "issue.updated",
        ctx.project.id,
        ctx.user.id,
        issue.id,
    ));
    Response::text(200, "ok")
}

// ---------- cross-project "my issues" board ----------

pub async fn my_board_page(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = user.locale.clone();
    let filter = filter_from(&req, false);
    let (assigned, statuses, trackers) = {
        let conn = state.db.lock().unwrap();
        (
            db::issues_assigned_to(&conn, user.id).unwrap_or_default(),
            db::list_statuses(&conn).unwrap_or_default(),
            db::list_trackers(&conn).unwrap_or_default(),
        )
    };
    let conn = state.db.lock().unwrap();
    let cards: Vec<Card> = assigned
        .into_iter()
        .filter(|(_, _, i)| {
            (filter.tracker_ids.is_empty() || filter.tracker_ids.contains(&i.tracker_id))
                && (filter.priorities.is_empty() || filter.priorities.contains(&i.priority))
        })
        .map(|(key, _name, i)| Card {
            assignee_label: user_label(&conn, i.assignee_id),
            project_key: key,
            overdue: false,
            issue: i,
        })
        .collect();
    drop(conn);
    let filter_html = filter_form(&lang, "/my/board", &filter, &trackers, None);
    let board = render_board(&lang, &statuses, &cards, 0, true);
    let crumbs = crate::web::root_crumbs(
        &lang,
        vec![(
            i18n::t(&lang, "board.my_title"),
            "/my/board".to_string(),
        )],
    );
    let body = format!(
        "{}<h1>{}</h1>{}<input type=\"hidden\" id=\"kb-csrf\" value=\"{}\">{}",
        crumbs,
        i18n::t(&lang, "board.my_heading"),
        filter_html,
        esc(&csrf),
        board
    );
    let title = i18n::t(&lang, "board.my_title");
    web::page(&title, Some(&user), &csrf, &body)
}
