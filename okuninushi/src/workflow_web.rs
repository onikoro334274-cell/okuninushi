//! Tracker / status / transition administration (DESIGN.md 5.2,
//! leftover-features phase).
//!
//! Trackers, statuses and transitions are site-global definitions
//! (their tables carry no project_id). Workflow administration
//! therefore edits one shared set of definitions. The page lives
//! under a project URL (`/:key/workflow`) and requires that
//! project's admin role; the page states plainly that edits apply to
//! every project.
//!
//! Safety rules (fail towards keeping existing data usable):
//!   * A tracker or status still used by any issue cannot be deleted
//!     (the delete is refused with an explanation, not cascaded).
//!   * The last remaining status cannot be deleted.
//!   * Names must be unique and non-empty (enforced in db.rs too).
//!   * Statuses named in code paths — the "completed" status the
//!     commit linker closes issues with, and the AI worker's default
//!     status names — are looked up by name; renaming one is allowed
//!     but the page warns that those integrations follow the name.

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::db::{self, User};
use crate::i18n;
use crate::web::{csrf_field, error_summary, esc, field, field_error, forbidden, load_project_for, not_found, page, redirect, require_user, user_label_text, FormError};
use crate::AppState;

struct Ctx {
    user: User,
    key: String,
    project: db::Project,
}

/// Load the project and require the admin role.
fn admin_ctx(state: &AppState, req: &Request) -> Result<Ctx, Response> {
    let user = require_user(state, &req.headers)?;
    let key = req.param("key").unwrap_or_default().to_string();
    let (project, role) = load_project_for(state, &user, &key).ok_or_else(not_found)?;
    if role != "admin" {
        return Err(forbidden());
    }
    Ok(Ctx { user, key, project })
}

fn check_csrf(req: &Request) -> Result<std::collections::HashMap<String, String>, Response> {
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return Err(forbidden());
    }
    Ok(form)
}

fn back(key: &str) -> Response {
    redirect(&format!("/{key}/workflow"))
}

/// State carried into a validation failure re-render:
/// the errors to summarize, the add-form values to restore, and —
/// for a failed row edit — the row's submitted values.
#[derive(Default)]
pub(crate) struct WfState {
    errors: Vec<FormError>,
    tracker_name: String,
    status_name: String,
    status_closed: bool,
    edit_tracker: Option<(i64, String, String)>,
    edit_status: Option<(i64, String, String, bool)>,
    /// One-line outcome of the standard-transition fill operation,
    /// shown above the matrices.
    notice: Option<String>,
}

pub async fn workflow_page(state: AppState, req: Request) -> Response {
    workflow_page_inner(&state, &req, None, None, 200)
}

pub(crate) fn workflow_page_inner(
    state: &AppState,
    req: &Request,
    wf: Option<WfState>,
    tpl: Option<crate::templates_web::TplState>,
    status: u16,
) -> Response {
    let wf = wf.unwrap_or_default();
    let tpl = tpl.unwrap_or_default();
    let ctx = match admin_ctx(state, req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &ctx.user.locale;
    let (trackers, statuses, counts_t, counts_s) = {
        let conn = state.db.lock().unwrap();
        let trackers = db::list_trackers(&conn).unwrap_or_default();
        let statuses = db::list_statuses(&conn).unwrap_or_default();
        let counts_t: Vec<i64> = trackers
            .iter()
            .map(|t| db::tracker_issue_count(&conn, t.id).unwrap_or(0))
            .collect();
        let counts_s: Vec<i64> = statuses
            .iter()
            .map(|s| db::status_issue_count(&conn, s.id).unwrap_or(0))
            .collect();
        (trackers, statuses, counts_t, counts_s)
    };

    // ----- tracker rows (edit form + delete button or "in use") -----
    let mut tracker_rows = String::new();
    for (t, used) in trackers.iter().zip(counts_t.iter()) {
        let delete_cell = if *used > 0 {
            i18n::tf(lang, "workflow.in_use", &[("count", &used.to_string())])
        } else {
            format!(
                "<form method=\"post\" action=\"/{}/workflow/trackers/{}/delete\">{}\
                 <button type=\"submit\">{}</button></form>",
                esc(&ctx.key),
                t.id,
                csrf_field(&csrf),
                i18n::t(lang, "common.delete")
            )
        };
        // A failed edit re-renders this row with the submitted
        // values instead of the stored ones.
        let (row_name, row_pos) = match &wf.edit_tracker {
            Some((id, name, pos)) if *id == t.id => (name.clone(), pos.clone()),
            _ => (t.name.clone(), t.position.to_string()),
        };
        let row_key = format!("tracker_{}", t.id);
        tracker_rows.push_str(&format!(
            "<tr><td colspan=\"4\"><form method=\"post\" action=\"/{}/workflow/trackers/{}\">{}\
             <label>{} <input id=\"field-{}\" name=\"name\" value=\"{}\" required></label> \
             <label>{} <input name=\"position\" type=\"number\" value=\"{}\" size=\"4\"></label> \
             <button type=\"submit\">{}</button>{}</form></td><td>{}</td></tr>",
            esc(&ctx.key),
            t.id,
            csrf_field(&csrf),
            i18n::t(lang, "dashboard.col.name"),
            row_key,
            esc(&row_name),
            i18n::t(lang, "workflow.position"),
            esc(&row_pos),
            i18n::t(lang, "common.save"),
            field_error(&wf.errors, &row_key),
            delete_cell
        ));
    }

    // ----- status rows -----
    let mut status_rows = String::new();
    for (s, used) in statuses.iter().zip(counts_s.iter()) {
        let delete_cell = if *used > 0 {
            i18n::tf(lang, "workflow.in_use", &[("count", &used.to_string())])
        } else if statuses.len() <= 1 {
            i18n::t(lang, "workflow.last_status")
        } else {
            format!(
                "<form method=\"post\" action=\"/{}/workflow/statuses/{}/delete\">{}\
                 <button type=\"submit\">{}</button></form>",
                esc(&ctx.key),
                s.id,
                csrf_field(&csrf),
                i18n::t(lang, "common.delete")
            )
        };
        let (row_name, row_pos, row_closed) = match &wf.edit_status {
            Some((id, name, pos, closed)) if *id == s.id => {
                (name.clone(), pos.clone(), *closed)
            }
            _ => (s.name.clone(), s.position.to_string(), s.is_closed),
        };
        let closed_checked = if row_closed { " checked" } else { "" };
        let row_key = format!("status_{}", s.id);
        status_rows.push_str(&format!(
            "<tr><td colspan=\"4\"><form method=\"post\" action=\"/{}/workflow/statuses/{}\">{}\
             <label>{} <input id=\"field-{}\" name=\"name\" value=\"{}\" required></label> \
             <label>{} <input name=\"position\" type=\"number\" value=\"{}\" size=\"4\"></label> \
             <label><input type=\"checkbox\" name=\"is_closed\"{}> {}</label> \
             <button type=\"submit\">{}</button>{}</form></td><td>{}</td></tr>",
            esc(&ctx.key),
            s.id,
            csrf_field(&csrf),
            i18n::t(lang, "dashboard.col.name"),
            row_key,
            esc(&row_name),
            i18n::t(lang, "workflow.position"),
            esc(&row_pos),
            closed_checked,
            i18n::t(lang, "workflow.is_closed"),
            i18n::t(lang, "common.save"),
            field_error(&wf.errors, &row_key),
            delete_cell
        ));
    }

    // ----- transition matrices, one per tracker -----
    let mut matrices = String::new();
    {
        let conn = state.db.lock().unwrap();
        for t in &trackers {
            let pairs = db::list_transitions(&conn, t.id).unwrap_or_default();
            let mut head = String::from("<tr><th></th>");
            for to in &statuses {
                head.push_str(&format!("<th>{}</th>", esc(&to.name)));
            }
            head.push_str("</tr>");
            let mut rows = String::new();
            for from in &statuses {
                rows.push_str(&format!("<tr><th>{}</th>", esc(&from.name)));
                for to in &statuses {
                    if from.id == to.id {
                        rows.push_str("<td>—</td>");
                    } else {
                        let checked = if pairs.contains(&(from.id, to.id)) {
                            " checked"
                        } else {
                            ""
                        };
                        rows.push_str(&format!(
                            "<td><input type=\"checkbox\" name=\"t_{}_{}\"{}></td>",
                            from.id, to.id, checked
                        ));
                    }
                }
                rows.push_str("</tr>");
            }
            matrices.push_str(&format!(
                "<h3>{}</h3><form method=\"post\" action=\"/{}/workflow/trackers/{}/transitions\">{}\
                 <div class=\"tbl-wrap\"><table>{}{}</table></div><p><button type=\"submit\">{}</button></p></form>",
                esc(&t.name),
                esc(&ctx.key),
                t.id,
                csrf_field(&csrf),
                head,
                rows,
                i18n::t(lang, "common.save")
            ));
        }
    }

    // ----- global issue templates -----
    let templates_section = {
        let conn = state.db.lock().unwrap();
        let templates = db::issue_templates_in_scope(&conn, None).unwrap_or_default();
        let people: Vec<(i64, String)> = db::list_users(&conn)
            .unwrap_or_default()
            .iter()
            .map(|u| (u.id, user_label_text(&u.display_name, &u.login)))
            .collect();
        crate::templates_web::section(
            lang,
            &csrf,
            &format!("/{}/workflow/templates", ctx.key),
            Some(&i18n::t(lang, "template.global_note")),
            &templates,
            &trackers,
            &people,
            &tpl,
        )
    };

    // ----- standard-transition fill -----
    let notice_html = match &wf.notice {
        Some(text) => format!("<p class=\"notice\" role=\"status\">{}</p>", esc(text)),
        None => String::new(),
    };
    let fill_section = format!(
        "<h2>{}</h2><p>{}</p>\
         <form method=\"post\" action=\"/{}/workflow/fill-transitions\">{}\
         <p><button type=\"submit\">{}</button></p></form>",
        i18n::t(lang, "workflow.fill.title"),
        i18n::t(lang, "workflow.fill.note"),
        esc(&ctx.key),
        csrf_field(&csrf),
        i18n::t(lang, "workflow.fill.button")
    );

    let crumbs = crate::web::project_crumbs(
        lang,
        &ctx.project,
        vec![(
            i18n::t(lang, "workflow.title"),
            format!("/{}/workflow", ctx.key),
        )],
    );
    let status_add_checked = if wf.status_closed { " checked" } else { "" };
    // The workflow page is project administration: it is reached
    // from the project settings page and highlights the Settings
    // tab.
    let tabs = crate::web::project_tabs(state, lang, &ctx.project, "admin", "settings");
    let body = format!(
        "{}{}<h1>{}</h1><p>{}</p>{}\
         <h2>{}</h2><div class=\"tbl-wrap\"><table>{}</table></div>\
         <form method=\"post\" action=\"/{}/workflow/trackers\">{}\
         <p><label>{} <input id=\"field-tracker_name\" name=\"name\" required value=\"{}\"></label>{} \
         <button type=\"submit\">{}</button></p></form>\
         <h2>{}</h2><div class=\"tbl-wrap\"><table>{}</table></div>\
         <form method=\"post\" action=\"/{}/workflow/statuses\">{}\
         <p><label>{} <input id=\"field-status_name\" name=\"name\" required value=\"{}\"></label>{} \
         <label><input type=\"checkbox\" name=\"is_closed\"{}> {}</label> \
         <button type=\"submit\">{}</button></p></form>\
         <p>{}</p>\
         <h2>{}</h2>{}{}{fill}{templates}",
        crumbs,
        tabs,
        i18n::t(lang, "workflow.title"),
        i18n::t(lang, "workflow.note"),
        error_summary(lang, &wf.errors),
        i18n::t(lang, "workflow.trackers"),
        tracker_rows,
        esc(&ctx.key),
        csrf_field(&csrf),
        i18n::t(lang, "dashboard.col.name"),
        esc(&wf.tracker_name),
        field_error(&wf.errors, "tracker_name"),
        i18n::t(lang, "common.add"),
        i18n::t(lang, "workflow.statuses"),
        status_rows,
        esc(&ctx.key),
        csrf_field(&csrf),
        i18n::t(lang, "dashboard.col.name"),
        esc(&wf.status_name),
        field_error(&wf.errors, "status_name"),
        status_add_checked,
        i18n::t(lang, "workflow.is_closed"),
        i18n::t(lang, "common.add"),
        i18n::t(lang, "workflow.rename_warning"),
        i18n::t(lang, "workflow.transitions"),
        matrices,
        notice_html,
        fill = fill_section,
        templates = templates_section
    );
    let title = i18n::t(lang, "workflow.title");
    let mut resp = page(&title, Some(&ctx.user), &csrf, &body);
    resp.status = status;
    resp
}

pub async fn tracker_create(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let name_raw = field(&form, "name");
    let name = name_raw.trim();
    let lang = &ctx.user.locale;
    if name.is_empty() {
        let wf = WfState {
            errors: vec![FormError::field(
                "tracker_name",
                i18n::t(lang, "workflow.error.name_required"),
            )],
            tracker_name: name_raw.clone(),
            ..Default::default()
        };
        return workflow_page_inner(&state, &req, Some(wf), None, 400);
    }
    let conn = state.db.lock().unwrap();
    match db::create_tracker(&conn, name) {
        Ok(_) => back(&ctx.key),
        Err(_) => {
            drop(conn);
            let wf = WfState {
                errors: vec![FormError::field(
                    "tracker_name",
                    i18n::t(lang, "workflow.error.duplicate_name"),
                )],
                tracker_name: name_raw.clone(),
                ..Default::default()
            };
            workflow_page_inner(&state, &req, Some(wf), None, 400)
        }
    }
}

pub async fn tracker_update(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let name_raw = field(&form, "name");
    let name = name_raw.trim();
    let position_raw = field(&form, "position");
    let lang = &ctx.user.locale;
    let row_key = format!("tracker_{id}");
    if name.is_empty() {
        let wf = WfState {
            errors: vec![FormError::field(
                row_key.clone(),
                i18n::t(lang, "workflow.error.name_required"),
            )],
            edit_tracker: Some((id, name_raw.clone(), position_raw.clone())),
            ..Default::default()
        };
        return workflow_page_inner(&state, &req, Some(wf), None, 400);
    }
    let position: i64 = position_raw.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match db::update_tracker(&conn, id, name, position) {
        Ok(()) => back(&ctx.key),
        Err(_) => {
            drop(conn);
            let wf = WfState {
                errors: vec![FormError::field(
                    row_key.clone(),
                    i18n::t(lang, "workflow.error.duplicate_name"),
                )],
                edit_tracker: Some((id, name_raw.clone(), position_raw.clone())),
                ..Default::default()
            };
            workflow_page_inner(&state, &req, Some(wf), None, 400)
        }
    }
}

pub async fn tracker_delete(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if check_csrf(&req).is_err() {
        return forbidden();
    }
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    // Safety: never delete a tracker that issues still use.
    let used = db::tracker_issue_count(&conn, id).unwrap_or(0);
    if used > 0 {
        drop(conn);
        let wf = WfState {
            errors: vec![FormError::global(i18n::tf(
                &ctx.user.locale,
                "workflow.in_use",
                &[("count", &used.to_string())],
            ))],
            ..Default::default()
        };
        return workflow_page_inner(&state, &req, Some(wf), None, 400);
    }
    let _ = db::delete_tracker(&conn, id);
    back(&ctx.key)
}

pub async fn status_create(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let name_raw = field(&form, "name");
    let name = name_raw.trim();
    let is_closed = form.contains_key("is_closed");
    let lang = &ctx.user.locale;
    if name.is_empty() {
        let wf = WfState {
            errors: vec![FormError::field(
                "status_name",
                i18n::t(lang, "workflow.error.name_required"),
            )],
            status_name: name_raw.clone(),
            status_closed: is_closed,
            ..Default::default()
        };
        return workflow_page_inner(&state, &req, Some(wf), None, 400);
    }
    let conn = state.db.lock().unwrap();
    match db::create_status(&conn, name, is_closed) {
        Ok(_) => back(&ctx.key),
        Err(_) => {
            drop(conn);
            let wf = WfState {
                errors: vec![FormError::field(
                    "status_name",
                    i18n::t(lang, "workflow.error.duplicate_name"),
                )],
                status_name: name_raw.clone(),
                status_closed: is_closed,
                ..Default::default()
            };
            workflow_page_inner(&state, &req, Some(wf), None, 400)
        }
    }
}

pub async fn status_update(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let name_raw = field(&form, "name");
    let name = name_raw.trim();
    let position_raw = field(&form, "position");
    let is_closed = form.contains_key("is_closed");
    let lang = &ctx.user.locale;
    let row_key = format!("status_{id}");
    if name.is_empty() {
        let wf = WfState {
            errors: vec![FormError::field(
                row_key.clone(),
                i18n::t(lang, "workflow.error.name_required"),
            )],
            edit_status: Some((id, name_raw.clone(), position_raw.clone(), is_closed)),
            ..Default::default()
        };
        return workflow_page_inner(&state, &req, Some(wf), None, 400);
    }
    let position: i64 = position_raw.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match db::update_status(&conn, id, name, is_closed, position) {
        Ok(()) => back(&ctx.key),
        Err(_) => {
            drop(conn);
            let wf = WfState {
                errors: vec![FormError::field(
                    row_key.clone(),
                    i18n::t(lang, "workflow.error.duplicate_name"),
                )],
                edit_status: Some((id, name_raw.clone(), position_raw.clone(), is_closed)),
                ..Default::default()
            };
            workflow_page_inner(&state, &req, Some(wf), None, 400)
        }
    }
}

pub async fn status_delete(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if check_csrf(&req).is_err() {
        return forbidden();
    }
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    // Safety: never delete a status that issues still use, and never
    // the last remaining status.
    let used = db::status_issue_count(&conn, id).unwrap_or(0);
    if used > 0 {
        drop(conn);
        let wf = WfState {
            errors: vec![FormError::global(i18n::tf(
                &ctx.user.locale,
                "workflow.in_use",
                &[("count", &used.to_string())],
            ))],
            ..Default::default()
        };
        return workflow_page_inner(&state, &req, Some(wf), None, 400);
    }
    if db::list_statuses(&conn).map(|v| v.len()).unwrap_or(0) <= 1 {
        drop(conn);
        let wf = WfState {
            errors: vec![FormError::global(i18n::t(
                &ctx.user.locale,
                "workflow.last_status",
            ))],
            ..Default::default()
        };
        return workflow_page_inner(&state, &req, Some(wf), None, 400);
    }
    let _ = db::delete_status(&conn, id);
    back(&ctx.key)
}

pub async fn transitions_update(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let tracker_id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    if db::tracker_by_id(&conn, tracker_id).ok().flatten().is_none() {
        return not_found();
    }
    let statuses = db::list_statuses(&conn).unwrap_or_default();
    let mut pairs = Vec::new();
    for from in &statuses {
        for to in &statuses {
            if from.id != to.id && form.contains_key(&format!("t_{}_{}", from.id, to.id)) {
                pairs.push((from.id, to.id));
            }
        }
    }
    let _ = db::set_transitions(&conn, tracker_id, &pairs);
    back(&ctx.key)
}

/// Fill the standard transitions every tracker is missing.
/// Only missing pairs are
/// added — existing transitions, standard or hand-adjusted, are
/// never rewritten — and the re-rendered page reports, per
/// tracker, how many were added, so the operator sees exactly
/// what changed. Idempotent: a second run adds nothing.
pub async fn transitions_fill(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if check_csrf(&req).is_err() {
        return forbidden();
    }
    let lang = ctx.user.locale.clone();
    let results = {
        let conn = state.db.lock().unwrap();
        db::fill_standard_transitions(&conn).unwrap_or_default()
    };
    let total: usize = results.iter().map(|(_, n)| *n).sum();
    let notice = if total == 0 {
        i18n::t(&lang, "workflow.fill.none")
    } else {
        let details: Vec<String> = results
            .iter()
            .filter(|(_, n)| *n > 0)
            .map(|(t, n)| format!("{}: +{}", t.name, n))
            .collect();
        i18n::tf(
            &lang,
            "workflow.fill.result",
            &[("details", &details.join("; ")), ("total", &total.to_string())],
        )
    };
    let wf = WfState {
        notice: Some(notice),
        ..Default::default()
    };
    workflow_page_inner(&state, &req, Some(wf), None, 200)
}
