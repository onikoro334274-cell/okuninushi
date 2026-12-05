//! Notification center pages:
//! `/notifications` lists the signed-in user's notifications
//! (newest first, unread rows highlighted), opening one marks it
//! read and continues to its target, and a bulk action marks
//! everything read. This module also owns the personal
//! notification-preferences submit (mail address + opt-in) used by
//! the section on /settings.
//!
//! The center is the event history; the dashboard to-dos remain
//! the work queue (items still waiting for the user). A
//! notification is written once when the event happens and stays
//! until read — it does not reappear when the underlying item
//! changes again.

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::db;
use crate::i18n;
use crate::web;
use crate::AppState;

pub async fn notifications_page(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &user.locale;
    let items = {
        let conn = state.db.lock().unwrap();
        db::list_notifications(&conn, user.id, 100).unwrap_or_default()
    };
    let crumbs = web::root_crumbs(
        lang,
        vec![(i18n::t(lang, "notifications.title"), "/notifications".to_string())],
    );
    let mut body = format!(
        "{}<h1>{}</h1>",
        crumbs,
        i18n::t(lang, "notifications.title")
    );
    if items.is_empty() {
        body.push_str(&format!("<p>{}</p>", i18n::t(lang, "notifications.empty")));
    } else {
        body.push_str(&format!(
            "<form method=\"post\" action=\"/notifications/read_all\" class=\"inline-form\">{}\
             <button type=\"submit\">{}</button></form>",
            web::csrf_field(&csrf),
            i18n::t(lang, "notifications.mark_all_read")
        ));
        let conn = state.db.lock().unwrap();
        let mut rows = String::new();
        for n in &items {
            let actor = db::user_by_id(&conn, n.actor_id)
                .ok()
                .flatten()
                .map(|u| u.display_name)
                .unwrap_or_default();
            let class = if n.read_at == 0 { " class=\"notif-unread\"" } else { "" };
            rows.push_str(&format!(
                "<tr{}><td><span class=\"badge\">{}</span></td>\
                 <td><form method=\"post\" action=\"/notifications/{}/open\" class=\"inline-form\">\
                 <button type=\"submit\" class=\"link-button\">{}</button></form>\
                 <div class=\"notif-body\">{}</div></td>\
                 <td>{}</td><td>{}</td></tr>",
                class,
                i18n::t(lang, &format!("notifications.kind.{}", n.kind)),
                n.id,
                web::esc(&n.title),
                web::esc(&n.body),
                web::esc(&actor),
                web::fmt_ts(n.created_at),
            ));
        }
        body.push_str(&format!(
            "<div class=\"tbl-wrap\"><table class=\"list\">{}</table></div>",
            rows
        ));
    }
    let title = i18n::t(lang, "notifications.title");
    web::page(&title, Some(&user), &csrf, &body)
}

/// Opening a notification marks it read (owner only) and redirects
/// to the notification's target URL.
pub async fn notification_open_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let id: i64 = req.param("id").unwrap_or("").parse().unwrap_or(0);
    let target = {
        let conn = state.db.lock().unwrap();
        let n = db::notification_by_id(&conn, id).ok().flatten();
        match n {
            Some(n) if n.user_id == user.id => {
                let _ = db::mark_notification_read(&conn, id, user.id);
                if n.url.starts_with('/') { n.url } else { "/notifications".to_string() }
            }
            _ => return web::not_found(),
        }
    };
    web::redirect(&target)
}

pub async fn notifications_read_all_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::mark_all_notifications_read(&conn, user.id);
    }
    web::redirect("/notifications")
}

/// Personal notification preferences from /settings: the mail
/// address and the opt-in checkbox. Mail additionally needs the
/// admin-side SMTP configuration before anything is sent.
pub async fn settings_notifications_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let email = web::field(&form, "notify_email").trim().to_string();
    if !email.is_empty() && (!email.contains('@') || email.chars().any(|c| c.is_whitespace())) {
        let msg = i18n::t(&user.locale, "settings.notify.error.email");
        let body = format!(
            "<h1>{}</h1><p class=\"error\">{}</p><p><a href=\"/settings\">{}</a></p>",
            i18n::t(&user.locale, "settings.title"),
            msg,
            i18n::t(&user.locale, "common.back")
        );
        return web::page(
            &i18n::t(&user.locale, "settings.title"),
            Some(&user),
            &futsunushi::csrf_token(&req.headers),
            &body,
        );
    }
    let enabled = web::field(&form, "mail_enabled") == "1";
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_notification_prefs(&conn, user.id, &email, enabled);
    }
    web::redirect("/settings")
}
