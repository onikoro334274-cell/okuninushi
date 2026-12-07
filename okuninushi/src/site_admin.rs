//! Site settings page: `/admin/site`, site admins only.
//!
//! Settings that live here: whether new-account registration is
//! open (the value is the site setting
//! `registration_open` — "1" / "0", absent = open — editable at
//! runtime, unlike the older `OKUNINUSHI_ALLOW_REGISTRATION`
//! environment switch, which remains as a hard kill switch that
//! always wins), the site default display time zone (key
//! `timezone`; absent = the `OKUNINUSHI_TIMEZONE` environment
//! value, see tz.rs for the resolution order), and the SMTP
//! configuration for the optional mail
//! notifications (keys `smtp_*`, the password is never
//! shown again after saving — the webhook-secret rule).

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::db;
use crate::i18n;
use crate::web::{self, FormError};
use crate::AppState;

fn render_page(state: &AppState, user: &db::User, csrf: &str, error: Option<&str>) -> Response {
    let lang = &user.locale;
    let open = {
        let conn = state.db.lock().unwrap();
        db::registration_open(&conn).unwrap_or(true)
    };
    let checked = if open { " checked" } else { "" };
    let env_note = if state.config.allow_registration {
        String::new()
    } else {
        format!(
            "<p class=\"err\" role=\"alert\">{}</p>",
            i18n::t(lang, "admin.site.env_disabled")
        )
    };
    let err = match error {
        Some(msg) => web::error_summary(lang, &[FormError::global(msg.to_string())]),
        None => String::new(),
    };
    let crumbs = web::root_crumbs(
        lang,
        vec![(i18n::t(lang, "nav.admin_site"), "/admin/site".to_string())],
    );
    // SMTP section: the mail feature exists only when a
    // host is set; the password field is always rendered empty and
    // an empty submit keeps the stored one.
    let smtp = {
        let conn = state.db.lock().unwrap();
        crate::kotoshironushi::smtp_settings(&conn)
    };
    let (smtp_host, smtp_port, smtp_from, smtp_user, sel_none, sel_starttls, sel_tls, pw_note) =
        match &smtp {
            Some(s) => (
                s.host.clone(),
                s.port.to_string(),
                s.from_addr.clone(),
                s.username.clone(),
                if s.security == "none" { " selected" } else { "" },
                if s.security == "starttls" { " selected" } else { "" },
                if s.security == "tls" { " selected" } else { "" },
                i18n::t(lang, "admin.site.smtp.password_set"),
            ),
            None => (
                String::new(),
                "25".to_string(),
                String::new(),
                String::new(),
                " selected",
                "",
                "",
                i18n::t(lang, "admin.site.smtp.password_unset"),
            ),
        };
    let smtp_form = format!(
        "<form method=\"post\" action=\"/admin/site/smtp\">{}\
         <fieldset><legend>{}</legend>\
         <p><label>{} <input name=\"smtp_host\" value=\"{}\"></label></p>\
         <p><label>{} <input name=\"smtp_port\" value=\"{}\" size=\"6\"></label></p>\
         <p><label>{} <select name=\"smtp_security\">\
         <option value=\"none\"{}>{}</option>\
         <option value=\"starttls\"{}>STARTTLS</option>\
         <option value=\"tls\"{}>{}</option></select></label></p>\
         <p><label>{} <input name=\"smtp_from\" value=\"{}\"></label></p>\
         <p><label>{} <input name=\"smtp_username\" value=\"{}\"></label></p>\
         <p><label>{} <input type=\"password\" name=\"smtp_password\" value=\"\"></label> <small>{}</small></p>\
         <p>{}</p></fieldset>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        web::csrf_field(csrf),
        i18n::t(lang, "admin.site.smtp.legend"),
        i18n::t(lang, "admin.site.smtp.host"),
        web::esc(&smtp_host),
        i18n::t(lang, "admin.site.smtp.port"),
        web::esc(&smtp_port),
        i18n::t(lang, "admin.site.smtp.security"),
        sel_none,
        i18n::t(lang, "admin.site.smtp.security.none"),
        sel_starttls,
        sel_tls,
        i18n::t(lang, "admin.site.smtp.security.tls"),
        i18n::t(lang, "admin.site.smtp.from"),
        web::esc(&smtp_from),
        i18n::t(lang, "admin.site.smtp.username"),
        web::esc(&smtp_user),
        i18n::t(lang, "admin.site.smtp.password"),
        pw_note,
        i18n::t(lang, "admin.site.smtp.note"),
        i18n::t(lang, "common.save")
    );
    // Forced password change: while on,
    // accounts created afterwards (admin UI / CLI / migration
    // import) must replace their initial password at first web
    // login. Existing accounts are not retroactively flagged.
    let pwc_on = {
        let conn = state.db.lock().unwrap();
        db::force_password_change_enabled(&conn).unwrap_or(false)
    };
    let pwc_checked = if pwc_on { " checked" } else { "" };
    let pwc_form = format!(
        "<form method=\"post\" action=\"/admin/site/password-change\">{}\
         <fieldset><legend>{}</legend>\
         <p><label><input type=\"checkbox\" name=\"force_password_change\" value=\"1\"{}> {}</label></p>\
         <p>{}</p></fieldset>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        web::csrf_field(csrf),
        i18n::t(lang, "admin.site.password_change.legend"),
        pwc_checked,
        i18n::t(lang, "admin.site.password_change.label"),
        i18n::t(lang, "admin.site.password_change.note"),
        i18n::t(lang, "common.save")
    );
    // Site default time zone: the input shows the stored site
    // setting (empty = the environment value applies); the
    // current line names the effective value and its source.
    let (tz_stored, tz_effective) = {
        let conn = state.db.lock().unwrap();
        let stored = db::site_setting(&conn, "timezone").ok().flatten();
        let effective =
            crate::tz::effective_site_default(&conn, &state.config.site_timezone);
        (stored, effective)
    };
    let tz_value_label = if tz_effective.spec.is_empty() {
        tz_effective.label.clone()
    } else {
        format!("{} ({})", tz_effective.spec, tz_effective.label)
    };
    let tz_current = if tz_stored.is_some() {
        i18n::tf(
            lang,
            "admin.site.timezone.current_setting",
            &[("value", &tz_value_label)],
        )
    } else {
        i18n::tf(
            lang,
            "admin.site.timezone.current_env",
            &[("value", &tz_value_label)],
        )
    };
    let tz_form = format!(
        "<form method=\"post\" action=\"/admin/site/timezone\">{}\
         <fieldset><legend>{}</legend>\
         <p>{}</p>\
         <p><label>{} <input name=\"timezone\" value=\"{}\" size=\"20\" placeholder=\"Asia/Tokyo\"></label></p>\
         <p>{}</p></fieldset>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        web::csrf_field(csrf),
        i18n::t(lang, "admin.site.timezone.legend"),
        tz_current,
        i18n::t(lang, "admin.site.timezone.label"),
        web::esc(tz_stored.as_deref().unwrap_or("")),
        i18n::t(lang, "admin.site.timezone.note"),
        i18n::t(lang, "common.save")
    );
    let body = format!(
        "{}<h1>{}</h1>{}{}\
         <form method=\"post\" action=\"/admin/site\">{}\
         <fieldset><legend>{}</legend>\
         <p><label><input type=\"checkbox\" name=\"registration_open\" value=\"1\"{}> {}</label></p>\
         <p>{}</p></fieldset>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>{}{}{}",
        crumbs,
        i18n::t(lang, "admin.site.title"),
        env_note,
        err,
        web::csrf_field(csrf),
        i18n::t(lang, "admin.site.registration.legend"),
        checked,
        i18n::t(lang, "admin.site.registration.label"),
        i18n::t(lang, "admin.site.registration.note"),
        i18n::t(lang, "common.save"),
        tz_form,
        pwc_form,
        smtp_form
    );
    let title = i18n::t(lang, "admin.site.title");
    web::page(&title, Some(user), csrf, &body)
}

pub async fn admin_site_page(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    if !user.is_admin {
        return web::forbidden();
    }
    let csrf = futsunushi::csrf_token(&req.headers);
    render_page(&state, &user, &csrf, None)
}

pub async fn admin_site_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    if !user.is_admin {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    // An unchecked checkbox is simply absent from the form data.
    let open = web::field(&form, "registration_open") == "1";
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_site_setting(
            &conn,
            "registration_open",
            Some(if open { "1" } else { "0" }),
        );
    }
    web::redirect("/admin/site")
}

/// Save the forced-password-change switch. Turning it on
/// flags only accounts created from then on; turning it off
/// stops new flagging. Accounts already
/// flagged stay flagged until they complete the change — the
/// flag is per-account state, not a live view of this switch.
pub async fn admin_password_change_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    if !user.is_admin {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let on = web::field(&form, "force_password_change") == "1";
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_site_setting(
            &conn,
            "force_password_change",
            Some(if on { "1" } else { "0" }),
        );
    }
    web::redirect("/admin/site")
}

/// Save the site default time zone (site setting `timezone`).
/// The value must parse as a zone name or a fixed offset;
/// anything else is rejected with an error and nothing is
/// stored. An empty value removes the setting, so the
/// `OKUNINUSHI_TIMEZONE` environment value applies again.
/// A user's own setting still wins over this default.
pub async fn site_timezone_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    if !user.is_admin {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let spec = web::field(&form, "timezone").trim().to_string();
    if !spec.is_empty() && crate::tz::parse(&spec).is_none() {
        let csrf = futsunushi::csrf_token(&req.headers);
        let msg = i18n::t(&user.locale, "admin.site.timezone.error.invalid");
        return render_page(&state, &user, &csrf, Some(&msg));
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_site_setting(
            &conn,
            "timezone",
            if spec.is_empty() {
                None
            } else {
                Some(spec.as_str())
            },
        );
    }
    web::redirect("/admin/site")
}

/// Save the SMTP settings. An empty host disables the
/// mail feature; an empty password field keeps the stored password
/// (it is never rendered back, like webhook secrets).
pub async fn admin_smtp_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    if !user.is_admin {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let host = web::field(&form, "smtp_host").trim().to_string();
    let port_raw = web::field(&form, "smtp_port").trim().to_string();
    let port: i64 = port_raw.parse().unwrap_or(0);
    if !host.is_empty() && !(1..=65535).contains(&port) {
        let csrf = futsunushi::csrf_token(&req.headers);
        let msg = i18n::t(&user.locale, "admin.site.smtp.error.port");
        return render_page(&state, &user, &csrf, Some(&msg));
    }
    let security = match web::field(&form, "smtp_security").as_str() {
        "starttls" => "starttls",
        "tls" => "tls",
        _ => "none",
    };
    {
        let conn = state.db.lock().unwrap();
        let set = |k: &str, v: &str| {
            let _ = db::set_site_setting(&conn, k, Some(v));
        };
        set("smtp_host", &host);
        set("smtp_port", &port_raw);
        set("smtp_security", security);
        set("smtp_from", web::field(&form, "smtp_from").trim());
        set("smtp_username", web::field(&form, "smtp_username").trim());
        let password = web::field(&form, "smtp_password");
        if !password.is_empty() {
            set("smtp_password", &password);
        }
    }
    web::redirect("/admin/site")
}
