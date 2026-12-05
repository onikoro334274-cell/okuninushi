//! Saved replies — personal canned comment texts,
//! managed under /settings/replies and inserted into issue/PR
//! comment boxes through a plain GET picker on those pages (no
//! JavaScript). Modeled on the SSH keys settings page.

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::db::{self, User};
use crate::i18n;
use crate::web::{
    self, csrf_field, error_summary, esc, field, field_error, FormError,
};
use crate::AppState;

fn replies_page_inner(
    state: &AppState,
    req: &Request,
    errors: &[FormError],
    title_value: &str,
    body_value: &str,
    status: u16,
) -> Response {
    let user = match web::require_user(state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &user.locale;
    let replies = {
        let conn = state.db.lock().unwrap();
        db::list_saved_replies(&conn, user.id).unwrap_or_default()
    };
    let mut rows = String::new();
    for r in &replies {
        rows.push_str(&format!(
            "<form method=\"post\" action=\"/settings/replies/{}\">{}\
             <p><label>{}<br><input name=\"title\" required value=\"{}\"></label></p>\
             <p><label>{}<br><textarea name=\"body\" rows=\"3\" cols=\"70\" required>{}</textarea></label></p>\
             <p><button type=\"submit\">{}</button></p></form>\
             <form method=\"post\" action=\"/settings/replies/{}/delete\">{}\
             <p><button type=\"submit\" class=\"btn-danger\">{}</button></p></form><hr>",
            r.id,
            csrf_field(&csrf),
            i18n::t(lang, "replies.name"),
            esc(&r.title),
            i18n::t(lang, "replies.body"),
            esc(&r.body),
            i18n::t(lang, "common.save"),
            r.id,
            csrf_field(&csrf),
            i18n::t(lang, "common.delete")
        ));
    }
    if replies.is_empty() {
        rows = format!("<p>{}</p>", i18n::t(lang, "replies.empty"));
    }
    let crumbs = web::root_crumbs(
        lang,
        vec![
            (i18n::t(lang, "settings.title"), "/settings".to_string()),
            (
                i18n::t(lang, "replies.title"),
                "/settings/replies".to_string(),
            ),
        ],
    );
    let body = format!(
        "{}<h1>{}</h1><p>{}</p>{}{}\
         <h2>{}</h2><form method=\"post\" action=\"/settings/replies\" class=\"vform\">{}\
         <p><label>{}<br><input id=\"field-title\" name=\"title\" required value=\"{}\"></label>{}</p>\
         <p><label>{}<br><textarea id=\"field-body\" name=\"body\" rows=\"3\" cols=\"70\" required>{}</textarea></label>{}</p>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        crumbs,
        i18n::t(lang, "replies.title"),
        i18n::t(lang, "replies.note"),
        error_summary(lang, errors),
        rows,
        i18n::t(lang, "replies.add"),
        csrf_field(&csrf),
        i18n::t(lang, "replies.name"),
        esc(title_value),
        field_error(errors, "title"),
        i18n::t(lang, "replies.body"),
        esc(body_value),
        field_error(errors, "body"),
        i18n::t(lang, "replies.add")
    );
    let title = i18n::t(lang, "replies.title");
    let mut resp = web::page(&title, Some(&user), &csrf, &body);
    resp.status = status;
    resp
}

pub async fn replies_page(state: AppState, req: Request) -> Response {
    replies_page_inner(&state, &req, &[], "", "", 200)
}

fn load_owned_reply(
    state: &AppState,
    req: &Request,
    user: &User,
) -> Result<db::SavedReply, Response> {
    let id: i64 = req
        .param("id")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    db::saved_reply_by_id(&conn, id)
        .ok()
        .flatten()
        .filter(|r| r.user_id == user.id)
        .ok_or_else(web::not_found)
}

pub async fn reply_create(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let title = field(&form, "title").trim().to_string();
    let body = field(&form, "body");
    let lang = &user.locale;
    let mut errors: Vec<FormError> = Vec::new();
    if title.is_empty() {
        errors.push(FormError::field(
            "title",
            i18n::t(lang, "replies.error.title_required"),
        ));
    }
    if body.trim().is_empty() {
        errors.push(FormError::field(
            "body",
            i18n::t(lang, "replies.error.body_required"),
        ));
    }
    if !errors.is_empty() {
        return replies_page_inner(&state, &req, &errors, &title, &body, 400);
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::create_saved_reply(&conn, user.id, &title, body.trim());
    }
    web::redirect("/settings/replies")
}

pub async fn reply_update(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let reply = match load_owned_reply(&state, &req, &user) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let title = field(&form, "title").trim().to_string();
    let body = field(&form, "body");
    if title.is_empty() || body.trim().is_empty() {
        return replies_page_inner(&state, &req, &[], &title, &body, 400);
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::update_saved_reply(&conn, reply.id, &title, body.trim());
    }
    web::redirect("/settings/replies")
}

pub async fn reply_delete(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let reply = match load_owned_reply(&state, &req, &user) {
        Ok(r) => r,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_saved_reply(&conn, reply.id);
    }
    web::redirect("/settings/replies")
}
