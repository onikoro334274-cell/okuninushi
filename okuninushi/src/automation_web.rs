//! Automation settings UI: the
//! transition-rule manager and the CI-failure auto-issue toggle on
//! the project settings page. Rules are create + delete only (the
//! same as for saved filters: change = delete and re-add);
//! the create form collects all validation errors, with
//! submitted values restored. The engine itself lives in
//! automation.rs.

use kunitokotachi::{Request, Response};
use std::collections::HashMap;

use crate::futsunushi;
use crate::db::{self, IssueStatus, Project, TransitionRule, User};
use crate::i18n;
use crate::web::{self, csrf_field, error_summary, esc, field, FormError};
use crate::AppState;

// ---------- form state ----------

#[derive(Clone, Default)]
pub struct RuleValues {
    pub trigger_kind: String,
    pub from_status_id: Option<i64>,
    pub to_status_id: Option<i64>,
    pub branch: String,
}

impl RuleValues {
    fn from_form(form: &HashMap<String, String>) -> Self {
        let parse_id = |name: &str| field(form, name).trim().parse::<i64>().ok();
        RuleValues {
            trigger_kind: field(form, "trigger_kind"),
            from_status_id: parse_id("from_status_id"),
            to_status_id: parse_id("to_status_id"),
            branch: field(form, "branch"),
        }
    }
}

#[derive(Default)]
pub struct RuleFormState {
    pub errors: Vec<FormError>,
    pub add: RuleValues,
}

// ---------- section renderer ----------

fn trigger_options(lang: &str, current: &str) -> String {
    let mut out = String::new();
    for (value, key) in [
        ("pr_merged", "automation.trigger.pr_merged"),
        ("ci_success", "automation.trigger.ci_success"),
    ] {
        let sel = if current == value { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{value}\"{sel}>{}</option>",
            i18n::t(lang, key)
        ));
    }
    out
}

fn status_options(
    lang: &str,
    statuses: &[IssueStatus],
    current: Option<i64>,
    allow_any: bool,
) -> String {
    let mut out = String::new();
    if allow_any {
        let sel = if current.is_none() || current == Some(0) {
            " selected"
        } else {
            ""
        };
        out.push_str(&format!(
            "<option value=\"0\"{sel}>{}</option>",
            i18n::t(lang, "automation.from_any")
        ));
    }
    for s in statuses {
        let sel = if current == Some(s.id) { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{sel}>{}</option>",
            s.id,
            esc(&s.name)
        ));
    }
    out
}

fn trigger_label(lang: &str, kind: &str) -> String {
    match kind {
        "pr_merged" => i18n::t(lang, "automation.trigger.pr_merged"),
        "ci_success" => i18n::t(lang, "automation.trigger.ci_success"),
        other => other.to_string(),
    }
}

/// The automation section of the project settings page: rule list
/// (with delete), the rule create form, and the CI-failure
/// auto-issue toggle form.
pub(crate) fn section(
    state: &AppState,
    project: &Project,
    lang: &str,
    csrf: &str,
    form_state: &RuleFormState,
) -> String {
    let conn = state.db.lock().unwrap();
    let rules = db::list_transition_rules(&conn, project.id).unwrap_or_default();
    let statuses = db::list_statuses(&conn).unwrap_or_default();
    let failure_on = db::ci_failure_issue_enabled(&conn, project.id).unwrap_or(false);
    let status_name = |id: i64| -> String {
        statuses
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "?".to_string())
    };
    let mut rows = String::new();
    for r in &rules {
        rows.push_str(&rule_row(project, csrf, r, lang, &status_name));
    }
    let table = if rules.is_empty() {
        String::new()
    } else {
        format!(
            "<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{}</table></div>",
            i18n::t(lang, "automation.col.trigger"),
            i18n::t(lang, "automation.col.transition"),
            i18n::t(lang, "automation.col.branch"),
            rows
        )
    };
    let checked = if failure_on { " checked" } else { "" };
    format!(
        "<h2>{title}</h2><p>{note}</p>{summary}{table}\
         <form method=\"post\" action=\"/{key}/settings/rules\">{csrf}\
         <p><label>{trigger_label} <select name=\"trigger_kind\">{trigger_opts}</select></label> \
         <label>{from_label} <select name=\"from_status_id\">{from_opts}</select></label> \
         <label>{to_label} <select name=\"to_status_id\">{to_opts}</select></label> \
         <label>{branch_label} <input name=\"branch\" value=\"{branch}\" size=\"16\"></label> \
         <button type=\"submit\">{add}</button></p></form>\
         <h3>{failure_title}</h3><p>{failure_note}</p>\
         <form method=\"post\" action=\"/{key}/settings/automation\">{csrf}\
         <p><label><input type=\"checkbox\" name=\"ci_failure_issue\"{checked}> {failure_label}</label> \
         <button type=\"submit\">{save}</button></p></form>",
        title = i18n::t(lang, "automation.title"),
        note = i18n::t(lang, "automation.note"),
        summary = error_summary(lang, &form_state.errors),
        table = table,
        key = esc(&project.key),
        csrf = csrf_field(csrf),
        trigger_label = i18n::t(lang, "automation.col.trigger"),
        trigger_opts = trigger_options(lang, &form_state.add.trigger_kind),
        from_label = i18n::t(lang, "automation.from"),
        from_opts = status_options(lang, &statuses, form_state.add.from_status_id, true),
        to_label = i18n::t(lang, "automation.to"),
        to_opts = status_options(lang, &statuses, form_state.add.to_status_id, false),
        branch_label = i18n::t(lang, "automation.col.branch"),
        branch = esc(&form_state.add.branch),
        add = i18n::t(lang, "common.add"),
        failure_title = i18n::t(lang, "automation.failure.title"),
        failure_note = i18n::t(lang, "automation.failure.note"),
        checked = checked,
        failure_label = i18n::t(lang, "automation.failure.label"),
        save = i18n::t(lang, "common.save"),
    )
}

fn rule_row(
    project: &Project,
    csrf: &str,
    rule: &TransitionRule,
    lang: &str,
    status_name: &dyn Fn(i64) -> String,
) -> String {
    let from = if rule.from_status_id == 0 {
        i18n::t(lang, "automation.from_any")
    } else {
        status_name(rule.from_status_id)
    };
    let branch = if rule.branch.is_empty() {
        i18n::t(lang, "automation.branch_any")
    } else {
        esc(&rule.branch)
    };
    format!(
        "<tr><td>{}</td><td>{} → {}</td><td>{}</td>\
         <td><form method=\"post\" action=\"/{}/settings/rules/{}/delete\">{}\
         <button type=\"submit\">{}</button></form></td></tr>",
        trigger_label(lang, &rule.trigger_kind),
        esc(&from),
        esc(&status_name(rule.to_status_id)),
        branch,
        esc(&project.key),
        rule.id,
        csrf_field(csrf),
        i18n::t(lang, "common.delete")
    )
}

// ---------- handlers ----------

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

pub async fn rule_create(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let values = RuleValues::from_form(&form);
    let mut errors: Vec<FormError> = Vec::new();
    if !matches!(values.trigger_kind.as_str(), "pr_merged" | "ci_success") {
        errors.push(FormError::field(
            "trigger_kind",
            i18n::t(lang, "automation.error.trigger_invalid"),
        ));
    }
    let conn = state.db.lock().unwrap();
    let statuses = db::list_statuses(&conn).unwrap_or_default();
    let exists = |id: i64| statuses.iter().any(|s| s.id == id);
    if let Some(from) = values.from_status_id {
        if from != 0 && !exists(from) {
            errors.push(FormError::field(
                "from_status_id",
                i18n::t(lang, "automation.error.status_invalid"),
            ));
        }
    }
    match values.to_status_id {
        Some(to) if exists(to) => {
            if values.from_status_id == Some(to) {
                errors.push(FormError::field(
                    "to_status_id",
                    i18n::t(lang, "automation.error.same_status"),
                ));
            }
        }
        _ => {
            errors.push(FormError::field(
                "to_status_id",
                i18n::t(lang, "automation.error.to_required"),
            ));
        }
    }
    if !errors.is_empty() {
        let st = RuleFormState {
            errors,
            add: values,
        };
        // The settings re-render locks the DB again — release this
        // lock first (std Mutex is not reentrant).
        drop(conn);
        return web::project_settings_page_inner(
            &state,
            &req,
            Some(web::SettingsForms {
                rule: Some(st),
                ..Default::default()
            }),
            400,
        );
    }
    let _ = db::create_transition_rule(
        &conn,
        ctx.project.id,
        &values.trigger_kind,
        values.from_status_id.unwrap_or(0),
        values.to_status_id.unwrap_or(0),
        values.branch.trim(),
        ctx.user.id,
    );
    web::redirect(&format!("/{}/settings", ctx.project.key))
}

pub async fn rule_delete(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if check_csrf(&req).is_err() {
        return web::forbidden();
    }
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    if let Ok(Some(rule)) = db::transition_rule_by_id(&conn, id) {
        if rule.project_id == ctx.project.id {
            let _ = db::delete_transition_rule(&conn, id);
        }
    }
    web::redirect(&format!("/{}/settings", ctx.project.key))
}

pub async fn automation_update(state: AppState, req: Request) -> Response {
    let ctx = match admin_ctx(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let enabled = form.contains_key("ci_failure_issue");
    let conn = state.db.lock().unwrap();
    let _ = db::set_ci_failure_issue(&conn, ctx.project.id, enabled, ctx.user.id);
    web::redirect(&format!("/{}/settings", ctx.project.key))
}
