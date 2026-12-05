//! Issue-template administration.
//!
//! Templates are Redmine-plugin style database rows in two scopes:
//! global (managed on the workflow page, next to the other
//! site-global definitions) and per-project (managed on the
//! project settings page). This module holds the shared form
//! machinery and the section renderer; the two pages embed the
//! section and the POST handlers live here, one set per scope.

use kunitokotachi::{Request, Response};
use std::collections::HashMap;

use crate::futsunushi;
use crate::db::{self, IssueTemplate, Project, Tracker, User};
use crate::i18n;
use crate::web::{
    self, csrf_field, error_summary, esc, field, field_error, FormError,
};
use crate::AppState;

// ---------- form state ----------

/// The values a template form renders with (raw where a failed
/// entry must survive the round trip, as on other issue forms).
#[derive(Clone, Default)]
pub struct TplValues {
    pub name: String,
    pub tracker_id: Option<i64>,
    pub subject: String,
    pub description: String,
    pub priority: Option<i64>,
    pub assignee_id: Option<i64>,
    pub is_default: bool,
    pub position: String,
}

impl TplValues {
    fn from_template(t: &IssueTemplate) -> Self {
        TplValues {
            name: t.name.clone(),
            tracker_id: t.tracker_id,
            subject: t.subject.clone(),
            description: t.description.clone(),
            priority: t.priority,
            assignee_id: t.assignee_id,
            is_default: t.is_default,
            position: t.position.to_string(),
        }
    }

    fn from_form(form: &HashMap<String, String>) -> Self {
        let parse_id = |name: &str| field(form, name).trim().parse::<i64>().ok();
        TplValues {
            name: field(form, "name"),
            tracker_id: parse_id("tracker_id"),
            subject: field(form, "subject"),
            description: field(form, "description"),
            priority: parse_id("priority"),
            assignee_id: parse_id("assignee_id"),
            is_default: form.contains_key("is_default"),
            position: field(form, "position"),
        }
    }
}

/// State carried into a validation-failure re-render of the host
/// page: the errors, the add form's submitted values, and — for a
/// failed row edit — that row's submitted values.
#[derive(Default)]
pub struct TplState {
    pub errors: Vec<FormError>,
    pub add: TplValues,
    pub edit: Option<(i64, TplValues)>,
}

// ---------- option lists ----------

fn tracker_options(lang: &str, trackers: &[Tracker], current: Option<i64>) -> String {
    let mut out = format!(
        "<option value=\"\"{}>{}</option>",
        if current.is_none() { " selected" } else { "" },
        i18n::t(lang, "template.all_trackers")
    );
    for t in trackers {
        let sel = if current == Some(t.id) { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            t.id,
            sel,
            esc(&t.name)
        ));
    }
    out
}

fn priority_options(lang: &str, current: Option<i64>) -> String {
    let mut out = format!(
        "<option value=\"\"{}>{}</option>",
        if current.is_none() { " selected" } else { "" },
        i18n::t(lang, "template.unspecified")
    );
    for p in 1..=4 {
        let sel = if current == Some(p) { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            p,
            sel,
            i18n::priority(lang, p)
        ));
    }
    out
}

fn assignee_options(
    lang: &str,
    people: &[(i64, String)],
    current: Option<i64>,
) -> String {
    let mut out = format!(
        "<option value=\"\"{}>{}</option>",
        if current.is_none() { " selected" } else { "" },
        i18n::t(lang, "common.unassigned")
    );
    for (uid, label) in people {
        let sel = if current == Some(*uid) { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            uid,
            sel,
            esc(label)
        ));
    }
    out
}

// ---------- section renderer ----------

fn form_fields(
    lang: &str,
    csrf: &str,
    trackers: &[Tracker],
    people: &[(i64, String)],
    values: &TplValues,
    name_field_key: &str,
    errors: &[FormError],
) -> String {
    let default_checked = if values.is_default { " checked" } else { "" };
    format!(
        "{csrf}\
         <label>{name_label} <input id=\"field-{key}\" name=\"name\" value=\"{name}\" required></label>{name_err} \
         <label>{tracker_label} <select name=\"tracker_id\">{tracker_opts}</select></label> \
         <label><input type=\"checkbox\" name=\"is_default\"{default_checked}> {default_label}</label> \
         <label>{position_label} <input name=\"position\" type=\"number\" size=\"4\" value=\"{position}\"></label><br>\
         <label>{subject_label} <input name=\"subject\" size=\"50\" value=\"{subject}\"></label><br>\
         <label>{desc_label}<br><textarea name=\"description\" rows=\"4\" cols=\"70\">{description}</textarea></label><br>\
         <label>{assignee_label} <select name=\"assignee_id\">{assignee_opts}</select></label> \
         <label>{priority_label} <select name=\"priority\">{priority_opts}</select></label> ",
        csrf = csrf_field(csrf),
        name_label = i18n::t(lang, "template.name"),
        key = name_field_key,
        name = esc(&values.name),
        name_err = field_error(errors, name_field_key),
        tracker_label = i18n::t(lang, "common.tracker"),
        tracker_opts = tracker_options(lang, trackers, values.tracker_id),
        default_label = i18n::t(lang, "template.is_default"),
        default_checked = default_checked,
        position_label = i18n::t(lang, "workflow.position"),
        position = esc(&values.position),
        subject_label = i18n::t(lang, "common.subject"),
        subject = esc(&values.subject),
        desc_label = i18n::t(lang, "issue.description_label"),
        description = esc(&values.description),
        assignee_label = i18n::t(lang, "common.assignee"),
        assignee_opts = assignee_options(lang, people, values.assignee_id),
        priority_label = i18n::t(lang, "common.priority"),
        priority_opts = priority_options(lang, values.priority),
    )
}

/// The templates section of an admin page. `base` is the POST
/// action prefix ("/<key>/workflow/templates" or
/// "/<key>/settings/templates"); `note` is an optional scope
/// explanation paragraph under the heading.
#[allow(clippy::too_many_arguments)]
pub fn section(
    lang: &str,
    csrf: &str,
    base: &str,
    note: Option<&str>,
    templates: &[IssueTemplate],
    trackers: &[Tracker],
    people: &[(i64, String)],
    state: &TplState,
) -> String {
    let mut rows = String::new();
    for t in templates {
        let values = match &state.edit {
            Some((id, v)) if *id == t.id => v.clone(),
            _ => TplValues::from_template(t),
        };
        let row_key = format!("tpl_{}", t.id);
        rows.push_str(&format!(
            "<tr><td colspan=\"4\"><form method=\"post\" action=\"{base}/{id}\">{fields}\
             <button type=\"submit\">{save}</button></form></td>\
             <td><form method=\"post\" action=\"{base}/{id}/delete\">{csrf}\
             <button type=\"submit\">{delete}</button></form></td></tr>",
            base = base,
            id = t.id,
            fields = form_fields(lang, csrf, trackers, people, &values, &row_key, &state.errors),
            save = i18n::t(lang, "common.save"),
            csrf = csrf_field(csrf),
            delete = i18n::t(lang, "common.delete"),
        ));
    }
    let note_html = note.map(|n| format!("<p>{}</p>", n)).unwrap_or_default();
    format!(
        "<h2>{title}</h2>{note}{summary}\
         <div class=\"tbl-wrap\"><table>{rows}</table></div>\
         <form method=\"post\" action=\"{base}\">{fields}\
         <button type=\"submit\">{add}</button></form>",
        title = i18n::t(lang, "template.title"),
        note = note_html,
        summary = error_summary(lang, &state.errors),
        rows = rows,
        base = base,
        fields = form_fields(
            lang,
            csrf,
            trackers,
            people,
            &state.add,
            "tpl_name",
            &state.errors
        ),
        add = i18n::t(lang, "common.add"),
    )
}

// ---------- shared save path ----------

struct AdminCtx {
    user: User,
    project: Project,
}

fn admin_ctx(state: &AppState, req: &Request) -> Result<AdminCtx, Response> {
    let user = web::require_user(state, &req.headers)?;
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = web::load_project_for(state, &user, &key).ok_or_else(web::not_found)?;
    if role != "admin" {
        return Err(web::forbidden());
    }
    Ok(AdminCtx { user, project })
}

fn check_csrf(req: &Request) -> Result<HashMap<String, String>, Response> {
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return Err(web::forbidden());
    }
    Ok(form)
}

/// Validate a submitted template form. `scope` is the owning
/// project (None = global); assignees of a project template must
/// be members of that project, global ones any existing user.
/// On failure returns the errors plus the values to restore.
fn parse_template_form(
    state: &AppState,
    scope: Option<i64>,
    form: &HashMap<String, String>,
    self_id: Option<i64>,
    lang: &str,
) -> Result<IssueTemplate, (Vec<FormError>, TplValues)> {
    let values = TplValues::from_form(form);
    let name_key = match self_id {
        Some(id) => format!("tpl_{id}"),
        None => "tpl_name".to_string(),
    };
    let mut errors: Vec<FormError> = Vec::new();
    let name = values.name.trim().to_string();
    if name.is_empty() {
        errors.push(FormError::field(
            name_key.clone(),
            i18n::t(lang, "template.error.name_required"),
        ));
    }
    let conn = state.db.lock().unwrap();
    if let Some(tid) = values.tracker_id {
        if db::tracker_by_id(&conn, tid).ok().flatten().is_none() {
            errors.push(FormError::global(i18n::t(
                lang,
                "issue.error.tracker_missing",
            )));
        }
    }
    if let Some(p) = values.priority {
        if !(1..=4).contains(&p) {
            errors.push(FormError::global(i18n::t(
                lang,
                "issue.error.priority_invalid",
            )));
        }
    }
    if let Some(uid) = values.assignee_id {
        match db::user_by_id(&conn, uid).ok().flatten() {
            None => errors.push(FormError::global(i18n::t(
                lang,
                "template.error.assignee_missing",
            ))),
            Some(_) => {
                if let Some(pid) = scope {
                    let members = db::members_with_ids(&conn, pid).unwrap_or_default();
                    if !members.iter().any(|(id, ..)| *id == uid) {
                        errors.push(FormError::global(i18n::t(
                            lang,
                            "issue.error.assignee_not_member",
                        )));
                    }
                }
            }
        }
    }
    // Position: empty means "keep / append" and is resolved by the
    // caller; a non-numeric entry is an error.
    let position: i64 = if values.position.trim().is_empty() {
        0
    } else {
        match values.position.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                errors.push(FormError::global(i18n::t(
                    lang,
                    "template.error.position_invalid",
                )));
                0
            }
        }
    };
    if !errors.is_empty() {
        return Err((errors, values));
    }
    Ok(IssueTemplate {
        id: self_id.unwrap_or(0),
        name,
        project_id: scope,
        tracker_id: values.tracker_id,
        subject: values.subject.clone(),
        description: values.description.clone(),
        priority: values.priority,
        assignee_id: values.assignee_id,
        is_default: values.is_default,
        position,
        created_by: 0,
        created_at: 0,
        updated_at: 0,
    })
}

fn next_position(state: &AppState, scope: Option<i64>) -> i64 {
    let conn = state.db.lock().unwrap();
    db::issue_templates_in_scope(&conn, scope)
        .unwrap_or_default()
        .iter()
        .map(|t| t.position)
        .max()
        .unwrap_or(0)
        + 1
}

enum SaveOutcome {
    Redirect(String),
    Error(TplState),
}

fn save_template(
    state: &AppState,
    scope: Option<i64>,
    user_id: i64,
    form: &HashMap<String, String>,
    self_id: Option<i64>,
    lang: &str,
    back_url: &str,
) -> SaveOutcome {
    let parsed = parse_template_form(state, scope, form, self_id, lang);
    let mut tpl = match parsed {
        Ok(t) => t,
        Err((errors, values)) => {
            let st = match self_id {
                Some(id) => TplState {
                    errors,
                    edit: Some((id, values)),
                    ..Default::default()
                },
                None => TplState {
                    errors,
                    add: values,
                    ..Default::default()
                },
            };
            return SaveOutcome::Error(st);
        }
    };
    if tpl.position == 0 {
        tpl.position = match self_id {
            Some(id) => {
                let conn = state.db.lock().unwrap();
                db::issue_template_by_id(&conn, id)
                    .ok()
                    .flatten()
                    .map(|t| t.position)
                    .unwrap_or(0)
            }
            None => next_position(state, scope),
        };
    }
    let conn = state.db.lock().unwrap();
    let result = match self_id {
        Some(_) => db::update_issue_template(&conn, &tpl),
        None => {
            tpl.created_by = user_id;
            db::create_issue_template(&conn, &tpl).map(|_| ())
        }
    };
    match result {
        Ok(()) => SaveOutcome::Redirect(back_url.to_string()),
        Err(_) => {
            // The only expected failure left is the scope-wide
            // name uniqueness check in db.rs.
            let name_key = match self_id {
                Some(id) => format!("tpl_{id}"),
                None => "tpl_name".to_string(),
            };
            let values = TplValues::from_form(form);
            let st = TplState {
                errors: vec![FormError::field(
                    name_key,
                    i18n::t(lang, "template.error.duplicate_name"),
                )],
                add: if self_id.is_none() {
                    values.clone()
                } else {
                    TplValues::default()
                },
                edit: self_id.map(|id| (id, values)),
            };
            SaveOutcome::Error(st)
        }
    }
}

// ---------- global scope handlers (workflow page) ----------

pub async fn workflow_template_create(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let back = format!("/{}/workflow", ctx.project.key);
    match save_template(&state, None, ctx.user.id, &form, None, &ctx.user.locale, &back) {
        SaveOutcome::Redirect(url) => web::redirect(&url),
        SaveOutcome::Error(st) => {
            crate::workflow_web::workflow_page_inner(&state, &req, None, Some(st), 400)
        }
    }
}

pub async fn workflow_template_update(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        match db::issue_template_by_id(&conn, id) {
            Ok(Some(t)) if t.project_id.is_none() => {}
            _ => return web::not_found(),
        }
    }
    let back = format!("/{}/workflow", ctx.project.key);
    match save_template(&state, None, ctx.user.id, &form, Some(id), &ctx.user.locale, &back) {
        SaveOutcome::Redirect(url) => web::redirect(&url),
        SaveOutcome::Error(st) => {
            crate::workflow_web::workflow_page_inner(&state, &req, None, Some(st), 400)
        }
    }
}

pub async fn workflow_template_delete(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if check_csrf(&req).is_err() {
        return web::forbidden();
    }
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    if let Ok(Some(t)) = db::issue_template_by_id(&conn, id) {
        if t.project_id.is_none() {
            let _ = db::delete_issue_template(&conn, id);
        }
    }
    web::redirect(&format!("/{}/workflow", ctx.project.key))
}

// ---------- project scope handlers (project settings page) ----------

pub async fn project_template_create(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let back = format!("/{}/settings", ctx.project.key);
    match save_template(
        &state,
        Some(ctx.project.id),
        ctx.user.id,
        &form,
        None,
        &ctx.user.locale,
        &back,
    ) {
        SaveOutcome::Redirect(url) => web::redirect(&url),
        SaveOutcome::Error(st) => {
            web::project_settings_page_inner(
                &state,
                &req,
                Some(web::SettingsForms {
                    tpl: Some(st),
                    ..Default::default()
                }),
                400,
            )
        }
    }
}

pub async fn project_template_update(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        match db::issue_template_by_id(&conn, id) {
            Ok(Some(t)) if t.project_id == Some(ctx.project.id) => {}
            _ => return web::not_found(),
        }
    }
    let back = format!("/{}/settings", ctx.project.key);
    match save_template(
        &state,
        Some(ctx.project.id),
        ctx.user.id,
        &form,
        Some(id),
        &ctx.user.locale,
        &back,
    ) {
        SaveOutcome::Redirect(url) => web::redirect(&url),
        SaveOutcome::Error(st) => {
            web::project_settings_page_inner(
                &state,
                &req,
                Some(web::SettingsForms {
                    tpl: Some(st),
                    ..Default::default()
                }),
                400,
            )
        }
    }
}

pub async fn project_template_delete(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if check_csrf(&req).is_err() {
        return web::forbidden();
    }
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    if let Ok(Some(t)) = db::issue_template_by_id(&conn, id) {
        if t.project_id == Some(ctx.project.id) {
            let _ = db::delete_issue_template(&conn, id);
        }
    }
    web::redirect(&format!("/{}/settings", ctx.project.key))
}
