//! Webhook administration UI: the
//! project-settings section, the site-defaults page
//! (`/admin/webhooks`), and the per-webhook delivery log pages.
//! Both scopes share the renderers and handlers; the scope comes
//! from the route (a `:key` param means project scope, its absence
//! the site defaults). On validation failure, forms show all
//! errors together and restore submitted values. The secret is
//! never re-displayed: an empty secret field on edit keeps the
//! stored one (the CI-variable precedent).

use kunitokotachi::{Request, Response};
use std::collections::HashMap;

use crate::futsunushi;
use crate::db::{self, Project, User, Webhook};
use crate::i18n;
use crate::web::{
    self, csrf_field, error_summary, esc, field, field_error, FormError,
};
use crate::kotoshironushi_hooks;
use crate::AppState;

// ---------- form state ----------

#[derive(Clone, Default)]
pub struct HookValues {
    pub name: String,
    pub url: String,
    pub secret: String,
    pub events: Vec<String>,
    pub active: bool,
}

impl HookValues {
    fn from_hook(h: &Webhook) -> Self {
        HookValues {
            name: h.name.clone(),
            url: h.url.clone(),
            // The stored secret is never rendered back.
            secret: String::new(),
            events: h
                .events
                .split(',')
                .map(|e| e.trim().to_string())
                .filter(|e| !e.is_empty())
                .collect(),
            active: h.active,
        }
    }

    fn from_form(form: &HashMap<String, String>) -> Self {
        HookValues {
            name: field(form, "name"),
            url: field(form, "url"),
            secret: field(form, "secret"),
            events: kotoshironushi_hooks::EVENT_NAMES
                .iter()
                .filter(|name| form.contains_key(&format!("event_{}", name.replace('.', "_"))))
                .map(|name| name.to_string())
                .collect(),
            active: form.contains_key("active"),
        }
    }
}

#[derive(Default)]
pub struct HookFormState {
    pub errors: Vec<FormError>,
    pub add: HookValues,
    pub edit: Option<(i64, HookValues)>,
}

// ---------- scope ----------

struct Scope {
    user: User,
    /// None = site defaults (project_id 0).
    project: Option<Project>,
    /// POST action prefix for the hook forms.
    base: String,
    /// Where create/update/delete redirect to.
    back: String,
}

impl Scope {
    fn project_id(&self) -> i64 {
        self.project.as_ref().map(|p| p.id).unwrap_or(0)
    }
}

fn resolve_scope(state: &AppState, req: &Request) -> Result<Scope, Response> {
    let user = web::require_user(state, &req.headers)?;
    match req.param("key") {
        Some(key) if !key.is_empty() => {
            let (project, role) =
                web::load_project_for(state, &user, key).ok_or_else(web::not_found)?;
            if role != "admin" {
                return Err(web::forbidden());
            }
            let base = format!("/{}/settings/webhooks", project.key);
            let back = format!("/{}/settings", project.key);
            Ok(Scope {
                user,
                project: Some(project),
                base,
                back,
            })
        }
        _ => {
            if !user.is_admin {
                return Err(web::forbidden());
            }
            Ok(Scope {
                user,
                project: None,
                base: "/admin/webhooks".to_string(),
                back: "/admin/webhooks".to_string(),
            })
        }
    }
}

fn check_csrf(req: &Request) -> Result<HashMap<String, String>, Response> {
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return Err(web::forbidden());
    }
    Ok(form)
}

// ---------- renderers ----------

fn event_checkboxes(lang: &str, selected: &[String]) -> String {
    let mut out = String::new();
    for name in kotoshironushi_hooks::EVENT_NAMES {
        let field_name = format!("event_{}", name.replace('.', "_"));
        let checked = if selected.iter().any(|e| e == name) {
            " checked"
        } else {
            ""
        };
        out.push_str(&format!(
            "<label><input type=\"checkbox\" name=\"{field_name}\"{checked}> <code>{}</code></label> ",
            i18n::t(lang, &format!("webhook.event.{}", name.replace('.', "_")))
        ));
    }
    out
}

fn form_fields(
    lang: &str,
    csrf: &str,
    values: &HookValues,
    name_key: &str,
    url_key: &str,
    errors: &[FormError],
    is_edit: bool,
) -> String {
    let active_checked = if values.active { " checked" } else { "" };
    let secret_note = if is_edit {
        i18n::t(lang, "webhook.secret.keep_note")
    } else {
        i18n::t(lang, "webhook.secret.note")
    };
    format!(
        "{csrf}\
         <label>{name_label} <input id=\"field-{name_key}\" name=\"name\" value=\"{name}\" required></label>{name_err}<br>\
         <label>{url_label} <input id=\"field-{url_key}\" name=\"url\" value=\"{url}\" size=\"50\" required></label>{url_err}<br>\
         <label>{secret_label} <input name=\"secret\" type=\"password\" autocomplete=\"off\" value=\"\"></label> <span>{secret_note}</span><br>\
         <span>{events_label}</span> {event_boxes}<br>\
         <label><input type=\"checkbox\" name=\"active\"{active_checked}> {active_label}</label> ",
        csrf = csrf_field(csrf),
        name_label = i18n::t(lang, "webhook.name"),
        name_key = name_key,
        name = esc(&values.name),
        name_err = field_error(errors, name_key),
        url_label = i18n::t(lang, "webhook.url"),
        url_key = url_key,
        url = esc(&values.url),
        url_err = field_error(errors, url_key),
        secret_label = i18n::t(lang, "webhook.secret"),
        secret_note = secret_note,
        events_label = i18n::t(lang, "webhook.events"),
        event_boxes = event_checkboxes(lang, &values.events),
        active_checked = active_checked,
        active_label = i18n::t(lang, "webhook.active"),
    )
}

fn hooks_admin(
    lang: &str,
    csrf: &str,
    base: &str,
    hooks: &[Webhook],
    state: &HookFormState,
) -> String {
    let mut rows = String::new();
    for h in hooks {
        let values = match &state.edit {
            Some((id, v)) if *id == h.id => v.clone(),
            _ => HookValues::from_hook(h),
        };
        let name_key = format!("hook_name_{}", h.id);
        let url_key = format!("hook_url_{}", h.id);
        rows.push_str(&format!(
            "<tr><td colspan=\"2\"><form method=\"post\" action=\"{base}/{id}\">{fields}\
             <button type=\"submit\">{save}</button></form></td>\
             <td><form method=\"post\" action=\"{base}/{id}/test\">{csrf}\
             <button type=\"submit\">{test}</button></form>\
             <p><a href=\"{base}/{id}/deliveries\">{deliveries}</a></p>\
             <form method=\"post\" action=\"{base}/{id}/delete\">{csrf}\
             <button type=\"submit\">{delete}</button></form></td></tr>",
            base = base,
            id = h.id,
            fields = form_fields(lang, csrf, &values, &name_key, &url_key, &state.errors, true),
            save = i18n::t(lang, "common.save"),
            csrf = csrf_field(csrf),
            test = i18n::t(lang, "webhook.test"),
            deliveries = i18n::t(lang, "webhook.deliveries"),
            delete = i18n::t(lang, "common.delete"),
        ));
    }
    format!(
        "{summary}\
         <div class=\"tbl-wrap\"><table>{rows}</table></div>\
         <form method=\"post\" action=\"{base}\">{fields}\
         <button type=\"submit\">{add}</button></form>",
        summary = error_summary(lang, &state.errors),
        rows = rows,
        base = base,
        fields = form_fields(
            lang,
            csrf,
            &state.add,
            "hook_name",
            "hook_url",
            &state.errors,
            false
        ),
        add = i18n::t(lang, "common.add"),
    )
}

/// The webhooks section of the project settings page.
pub(crate) fn section(
    state: &AppState,
    project: &Project,
    lang: &str,
    csrf: &str,
    form_state: &HookFormState,
) -> String {
    let conn = state.db.lock().unwrap();
    let hooks = db::list_webhooks(&conn, project.id).unwrap_or_default();
    format!(
        "<h2>{}</h2><p>{}</p>{}",
        i18n::t(lang, "webhook.title"),
        i18n::t(lang, "webhook.note"),
        hooks_admin(
            lang,
            csrf,
            &format!("/{}/settings/webhooks", project.key),
            &hooks,
            form_state
        )
    )
}

/// The site-defaults page (/admin/webhooks).
pub async fn admin_webhooks_page(state: AppState, req: Request) -> Response {
    admin_webhooks_page_inner(&state, &req, &HookFormState::default(), 200)
}

fn admin_webhooks_page_inner(
    state: &AppState,
    req: &Request,
    form_state: &HookFormState,
    status_code: u16,
) -> Response {
    let scope = match resolve_scope(state, req) {
        Ok(s) if s.project.is_none() => s,
        Ok(_) => return web::not_found(),
        Err(r) => return r,
    };
    let lang = scope.user.locale.clone();
    let csrf = futsunushi::csrf_token(&req.headers);
    let hooks = {
        let conn = state.db.lock().unwrap();
        db::list_webhooks(&conn, 0).unwrap_or_default()
    };
    let crumbs = web::root_crumbs(
        &lang,
        vec![(i18n::t(&lang, "nav.admin_webhooks"), "/admin/webhooks".to_string())],
    );
    let body = format!(
        "{}<h1>{}</h1><p>{}</p>{}",
        crumbs,
        i18n::t(&lang, "webhook.site.title"),
        i18n::t(&lang, "webhook.site.note"),
        hooks_admin(&lang, &csrf, "/admin/webhooks", &hooks, form_state)
    );
    let mut resp = web::page(
        &i18n::t(&lang, "webhook.site.title"),
        Some(&scope.user),
        &csrf,
        &body,
    );
    resp.status = status_code;
    resp
}

// ---------- save path ----------

enum SaveOutcome {
    Redirect(String),
    Error(HookFormState),
}

fn save_hook(
    state: &AppState,
    scope: &Scope,
    form: &HashMap<String, String>,
    self_id: Option<i64>,
) -> SaveOutcome {
    let lang = &scope.user.locale;
    let values = HookValues::from_form(form);
    let name_key = match self_id {
        Some(id) => format!("hook_name_{id}"),
        None => "hook_name".to_string(),
    };
    let url_key = match self_id {
        Some(id) => format!("hook_url_{id}"),
        None => "hook_url".to_string(),
    };
    let mut errors: Vec<FormError> = Vec::new();
    if values.name.trim().is_empty() {
        errors.push(FormError::field(
            name_key.clone(),
            i18n::t(lang, "webhook.error.name_required"),
        ));
    }
    let url = values.url.trim().to_string();
    if url.is_empty() {
        errors.push(FormError::field(
            url_key.clone(),
            i18n::t(lang, "webhook.error.url_required"),
        ));
    } else if let Err(msg) = kotoshironushi_hooks::validate_url(&url) {
        let _ = msg;
        errors.push(FormError::field(
            url_key.clone(),
            i18n::t(lang, "webhook.error.url_invalid"),
        ));
    }
    if values.events.is_empty() {
        errors.push(FormError::global(i18n::t(
            lang,
            "webhook.error.events_required",
        )));
    }
    if !errors.is_empty() {
        return SaveOutcome::Error(HookFormState {
            errors,
            add: if self_id.is_none() {
                values.clone()
            } else {
                HookValues::default()
            },
            edit: self_id.map(|id| (id, values)),
        });
    }
    let conn = state.db.lock().unwrap();
    let events = values.events.join(",");
    let result = match self_id {
        None => db::create_webhook(
            &conn,
            scope.project_id(),
            values.name.trim(),
            &url,
            values.secret.trim(),
            &events,
            values.active,
            scope.user.id,
        )
        .map(|_| ()),
        Some(id) => {
            let secret = if values.secret.trim().is_empty() {
                None
            } else {
                Some(values.secret.trim())
            };
            db::update_webhook(
                &conn,
                id,
                values.name.trim(),
                &url,
                secret,
                &events,
                values.active,
            )
        }
    };
    match result {
        Ok(()) => SaveOutcome::Redirect(scope.back.clone()),
        Err(_) => SaveOutcome::Error(HookFormState {
            errors: vec![FormError::global(i18n::t(
                lang,
                "webhook.error.save_failed",
            ))],
            add: values.clone(),
            edit: self_id.map(|id| (id, values)),
        }),
    }
}

fn rerender(
    state: &AppState,
    req: &Request,
    scope: &Scope,
    st: HookFormState,
) -> Response {
    match &scope.project {
        Some(_) => web::project_settings_page_inner(
            state,
            req,
            Some(web::SettingsForms {
                hook: Some(st),
                ..Default::default()
            }),
            400,
        ),
        None => admin_webhooks_page_inner(state, req, &st, 400),
    }
}

// ---------- handlers ----------

pub async fn webhook_create(state: AppState, req: Request) -> Response {
    let scope = match resolve_scope(&state, &req) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    match save_hook(&state, &scope, &form, None) {
        SaveOutcome::Redirect(url) => web::redirect(&url),
        SaveOutcome::Error(st) => rerender(&state, &req, &scope, st),
    }
}

pub async fn webhook_update(state: AppState, req: Request) -> Response {
    let scope = match resolve_scope(&state, &req) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let form = match check_csrf(&req) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        match db::webhook_by_id(&conn, id) {
            Ok(Some(h)) if h.project_id == scope.project_id() => {}
            _ => return web::not_found(),
        }
    }
    match save_hook(&state, &scope, &form, Some(id)) {
        SaveOutcome::Redirect(url) => web::redirect(&url),
        SaveOutcome::Error(st) => rerender(&state, &req, &scope, st),
    }
}

pub async fn webhook_delete(state: AppState, req: Request) -> Response {
    let scope = match resolve_scope(&state, &req) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if check_csrf(&req).is_err() {
        return web::forbidden();
    }
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    if let Ok(Some(h)) = db::webhook_by_id(&conn, id) {
        if h.project_id == scope.project_id() {
            let _ = db::delete_webhook(&conn, id);
        }
    }
    web::redirect(&scope.back)
}

fn load_hook(state: &AppState, scope: &Scope, req: &Request) -> Result<Webhook, Response> {
    let id: i64 = req.param("id").unwrap_or_default().parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match db::webhook_by_id(&conn, id) {
        Ok(Some(h)) if h.project_id == scope.project_id() => Ok(h),
        _ => Err(web::not_found()),
    }
}

pub async fn webhook_test(state: AppState, req: Request) -> Response {
    let scope = match resolve_scope(&state, &req) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if check_csrf(&req).is_err() {
        return web::forbidden();
    }
    let hook = match load_hook(&state, &scope, &req) {
        Ok(h) => h,
        Err(r) => return r,
    };
    kotoshironushi_hooks::queue_test_delivery(&state, &hook, scope.user.id);
    web::redirect(&format!("{}/{}/deliveries", scope.base, hook.id))
}

// ---------- deliveries ----------

pub async fn deliveries_page(state: AppState, req: Request) -> Response {
    let scope = match resolve_scope(&state, &req) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let hook = match load_hook(&state, &scope, &req) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let lang = scope.user.locale.clone();
    let csrf = futsunushi::csrf_token(&req.headers);
    let deliveries = {
        let conn = state.db.lock().unwrap();
        db::list_webhook_deliveries(&conn, hook.id, 50).unwrap_or_default()
    };
    let mut rows = String::new();
    for d in &deliveries {
        let status_cell = if d.error.is_empty() {
            format!(
                "<span class=\"badge\">{}</span>",
                i18n::t(&lang, &format!("webhook.delivery.{}", d.status))
            )
        } else {
            format!(
                "<span class=\"badge\">{}</span><br><span class=\"err\">{}</span>",
                i18n::t(&lang, &format!("webhook.delivery.{}", d.status)),
                esc(&d.error)
            )
        };
        let code = if d.response_code == 0 {
            "—".to_string()
        } else {
            d.response_code.to_string()
        };
        rows.push_str(&format!(
            "<tr><td>{}</td><td><code>{}</code></td><td>{}</td><td class=\"num\">{}</td>\
             <td class=\"num\">{} ms</td>\
             <td><form method=\"post\" action=\"{}/{}/deliveries/{}/redeliver\">{}\
             <button type=\"submit\">{}</button></form>\
             <details><summary>{}</summary><pre>{}</pre></details></td></tr>",
            web::fmt_ts(d.created_at),
            esc(&d.event),
            status_cell,
            code,
            d.duration_ms,
            scope.base,
            hook.id,
            d.id,
            csrf_field(&csrf),
            i18n::t(&lang, "webhook.redeliver"),
            i18n::t(&lang, "webhook.delivery.payload"),
            esc(&d.payload),
        ));
    }
    let table = if deliveries.is_empty() {
        format!("<p>{}</p>", i18n::t(&lang, "webhook.delivery.none"))
    } else {
        format!(
            "<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{}</table></div>",
            i18n::t(&lang, "webhook.delivery.time"),
            i18n::t(&lang, "webhook.delivery.event"),
            i18n::t(&lang, "webhook.delivery.status"),
            i18n::t(&lang, "webhook.delivery.code"),
            i18n::t(&lang, "webhook.delivery.duration"),
            rows
        )
    };
    let heading = i18n::tf(
        &lang,
        "webhook.delivery.title",
        &[("name", &hook.name)],
    );
    let mut sidebar: Option<String> = None;
    let body = match &scope.project {
        Some(project) => {
            let crumbs = web::project_crumbs(
                &lang,
                project,
                vec![
                    (i18n::t(&lang, "nav.settings"), format!("/{}/settings", project.key)),
                    (i18n::t(&lang, "webhook.title"), format!("/{}/settings", project.key)),
                    (heading.clone(), format!("{}/{}/deliveries", scope.base, hook.id)),
                ],
            );
            // resolve_scope has already verified the admin role.
            sidebar = Some(web::project_sidebar(&state, &lang, project, "admin", "settings"));
            format!("{crumbs}<h1>{}</h1>{}", esc(&heading), table)
        }
        None => {
            let crumbs = web::root_crumbs(
                &lang,
                vec![
                    (i18n::t(&lang, "nav.admin_webhooks"), "/admin/webhooks".to_string()),
                    (heading.clone(), format!("{}/{}/deliveries", scope.base, hook.id)),
                ],
            );
            format!("{}<h1>{}</h1>{}", crumbs, esc(&heading), table)
        }
    };
    match sidebar {
        Some(sidebar) => web::page_project(&heading, Some(&scope.user), &csrf, &body, sidebar),
        None => web::page(&heading, Some(&scope.user), &csrf, &body),
    }
}

pub async fn delivery_redeliver(state: AppState, req: Request) -> Response {
    let scope = match resolve_scope(&state, &req) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if check_csrf(&req).is_err() {
        return web::forbidden();
    }
    let hook = match load_hook(&state, &scope, &req) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let did: i64 = req.param("did").unwrap_or_default().parse().unwrap_or(0);
    let delivery = {
        let conn = state.db.lock().unwrap();
        db::webhook_delivery_by_id(&conn, did)
            .ok()
            .flatten()
            .filter(|d| d.webhook_id == hook.id)
    };
    if let Some(d) = delivery {
        kotoshironushi_hooks::redeliver(&state, &hook, &d);
    }
    web::redirect(&format!("{}/{}/deliveries", scope.base, hook.id))
}
