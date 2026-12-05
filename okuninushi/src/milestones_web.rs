//! Milestone web UI (DESIGN.md section 5.19).
//!
//! Project-level release units: a name, an optional due date and a
//! description, open/closed state, and a progress readout computed
//! from the issues assigned to the milestone. The Gantt chart shows
//! each issue's schedule; milestones group issues by release —
//! the list page states that split so the two are not confused.

use kunitokotachi::{Request, Response};

use crate::db::{self, Project, User};
use crate::futsunushi;
use crate::i18n;
use crate::web::{self, csrf_field, error_summary, esc, field, field_error, FormError};
use crate::AppState;

pub(crate) fn can_write(role: &str) -> bool {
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

fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && s.chars().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

/// Validate the shared milestone form fields. Returns
/// (name, due_date, description) or the errors to re-render.
fn parse_form(
    form: &std::collections::HashMap<String, String>,
    lang: &str,
) -> Result<(String, Option<String>, String), Vec<FormError>> {
    let mut errors = Vec::new();
    let name = field(form, "name").trim().to_string();
    if name.is_empty() {
        errors.push(FormError::field(
            "name",
            i18n::t(lang, "milestone.error.name_required"),
        ));
    }
    let due_raw = field(form, "due_date").trim().to_string();
    let due_date = if due_raw.is_empty() {
        None
    } else if valid_date(&due_raw) {
        Some(due_raw)
    } else {
        errors.push(FormError::field(
            "due_date",
            i18n::tf(lang, "issue.error.date_format", &[("value", &due_raw)]),
        ));
        None
    };
    let description = field(form, "description").trim().to_string();
    if errors.is_empty() {
        Ok((name, due_date, description))
    } else {
        Err(errors)
    }
}

pub async fn milestones_page(state: AppState, req: Request) -> Response {
    render_page(&state, &req, &[], "", "", "")
}

fn render_page(
    state: &AppState,
    req: &Request,
    errors: &[FormError],
    name_value: &str,
    due_value: &str,
    desc_value: &str,
) -> Response {
    let ctx = match load(state, req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let writable = can_write(&ctx.role);
    let (milestones, progresses) = {
        let conn = state.db.lock().unwrap();
        let ms = db::list_milestones(&conn, ctx.project.id).unwrap_or_default();
        let ps: Vec<(i64, i64)> = ms
            .iter()
            .map(|m| db::milestone_progress(&conn, m.id).unwrap_or((0, 0)))
            .collect();
        (ms, ps)
    };

    let mut list = String::new();
    if milestones.is_empty() {
        list.push_str(&format!("<p>{}</p>", i18n::t(lang, "milestone.none")));
    }
    for (m, (closed, total)) in milestones.iter().zip(progresses.iter()) {
        let pct = if *total > 0 { closed * 100 / total } else { 0 };
        let state_label = if m.is_closed {
            i18n::t(lang, "milestone.status.closed")
        } else {
            i18n::t(lang, "milestone.status.open")
        };
        let due = m
            .due_date
            .as_deref()
            .map(|d| {
                i18n::tf(lang, "milestone.due", &[("date", d)])
            })
            .unwrap_or_default();
        let desc = if m.description.is_empty() {
            String::new()
        } else {
            format!("<p>{}</p>", esc(&m.description))
        };
        let edit = if writable {
            format!(
                "<form method=\"post\" action=\"/{key}/milestones/{id}\">{csrf}\
                 <p><label>{name_label} <input name=\"name\" required value=\"{name}\"></label> \
                 <label>{due_label} <input name=\"due_date\" type=\"date\" value=\"{due_val}\"></label></p>\
                 <p><label>{desc_label}<br><textarea name=\"description\" rows=\"2\" cols=\"60\">{desc_val}</textarea></label></p>\
                 <p><button type=\"submit\">{save}</button></p></form>\
                 <form method=\"post\" action=\"/{key}/milestones/{id}/closed\">{csrf}\
                 <input type=\"hidden\" name=\"closed\" value=\"{closed_val}\">\
                 <button type=\"submit\">{toggle}</button></form>",
                key = esc(&ctx.project.key),
                id = m.id,
                csrf = csrf_field(&ctx.csrf),
                name_label = i18n::t(lang, "dashboard.col.name"),
                name = esc(&m.name),
                due_label = i18n::t(lang, "common.due_date"),
                due_val = esc(m.due_date.as_deref().unwrap_or("")),
                desc_label = i18n::t(lang, "milestone.description"),
                desc_val = esc(&m.description),
                save = i18n::t(lang, "common.save"),
                closed_val = if m.is_closed { "0" } else { "1" },
                toggle = if m.is_closed {
                    i18n::t(lang, "milestone.reopen")
                } else {
                    i18n::t(lang, "milestone.close")
                },
            )
        } else {
            String::new()
        };
        list.push_str(&format!(
            "<section><h2>{name} <span class=\"badge {cls}\">{state}</span></h2>\
             <p>{due}</p>{desc}\
             <p><span class=\"pbar\"><span class=\"pfill\" style=\"width:{pct}%\"></span></span> \
             {progress}</p>{edit}</section>",
            name = esc(&m.name),
            cls = if m.is_closed { "st-closed" } else { "st-open" },
            state = state_label,
            due = due,
            desc = desc,
            pct = pct,
            progress = i18n::tf(
                lang,
                "milestone.progress_value",
                &[
                    ("closed", &closed.to_string()),
                    ("total", &total.to_string()),
                    ("pct", &pct.to_string()),
                ],
            ),
            edit = edit,
        ));
    }

    let create_form = if writable {
        format!(
            "<h2>{}</h2>{}<form method=\"post\" action=\"/{}/milestones\">{}\
             <p><label>{} <input id=\"field-name\" name=\"name\" required value=\"{}\"></label>{} \
             <label>{} <input name=\"due_date\" type=\"date\" value=\"{}\"></label></p>\
             <p><label>{}<br><textarea name=\"description\" rows=\"2\" cols=\"60\">{}</textarea></label></p>\
             <p><button type=\"submit\">{}</button></p></form>",
            i18n::t(lang, "milestone.create"),
            error_summary(lang, errors),
            esc(&ctx.project.key),
            csrf_field(&ctx.csrf),
            i18n::t(lang, "dashboard.col.name"),
            esc(name_value),
            field_error(errors, "name"),
            i18n::t(lang, "common.due_date"),
            esc(due_value),
            i18n::t(lang, "milestone.description"),
            esc(desc_value),
            i18n::t(lang, "milestone.create"),
        )
    } else {
        String::new()
    };

    let crumbs = web::project_crumbs(
        lang,
        &ctx.project,
        vec![(
            i18n::t(lang, "milestone.title"),
            format!("/{}/milestones", ctx.project.key),
        )],
    );
    let tabs = web::project_tabs(state, lang, &ctx.project, &ctx.role, "milestones");
    let body = format!(
        "{crumbs}{tabs}<h1>{}</h1><p>{}</p>{create_form}{list}",
        i18n::t(lang, "milestone.title"),
        i18n::t(lang, "milestone.note"),
        crumbs = crumbs,
        tabs = tabs,
        create_form = create_form,
        list = list,
    );
    let title = i18n::t(lang, "milestone.title");
    web::page(&title, Some(&ctx.user), &ctx.csrf, &body)
}

pub async fn milestone_create(state: AppState, req: Request) -> Response {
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
    match parse_form(&form, &ctx.user.locale) {
        Ok((name, due_date, description)) => {
            {
                let conn = state.db.lock().unwrap();
                let _ = db::create_milestone(
                    &conn,
                    ctx.project.id,
                    &name,
                    due_date.as_deref(),
                    &description,
                );
            }
            web::redirect(&format!("/{}/milestones", ctx.project.key))
        }
        Err(errors) => render_page(
            &state,
            &req,
            &errors,
            &field(&form, "name"),
            &field(&form, "due_date"),
            &field(&form, "description"),
        ),
    }
}

fn load_milestone(state: &AppState, ctx: &Ctx, req: &Request) -> Result<db::Milestone, Response> {
    let id: i64 = req
        .param("id")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    db::milestone_by_id(&conn, id)
        .ok()
        .flatten()
        .filter(|m| m.project_id == ctx.project.id)
        .ok_or_else(web::not_found)
}

pub async fn milestone_update(state: AppState, req: Request) -> Response {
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
    let milestone = match load_milestone(&state, &ctx, &req) {
        Ok(m) => m,
        Err(r) => return r,
    };
    match parse_form(&form, &ctx.user.locale) {
        Ok((name, due_date, description)) => {
            {
                let conn = state.db.lock().unwrap();
                let _ = db::update_milestone(
                    &conn,
                    milestone.id,
                    &name,
                    due_date.as_deref(),
                    &description,
                );
            }
            web::redirect(&format!("/{}/milestones", ctx.project.key))
        }
        Err(errors) => render_page(
            &state,
            &req,
            &errors,
            &field(&form, "name"),
            &field(&form, "due_date"),
            &field(&form, "description"),
        ),
    }
}

pub async fn milestone_closed(state: AppState, req: Request) -> Response {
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
    let milestone = match load_milestone(&state, &ctx, &req) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let closed = field(&form, "closed") == "1";
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_milestone_closed(&conn, milestone.id, closed);
    }
    web::redirect(&format!("/{}/milestones", ctx.project.key))
}
