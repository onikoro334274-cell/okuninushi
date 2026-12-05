//! Site user administration: `/admin/users`, site
//! admins only.
//!
//! Before this module accounts could only appear through
//! self-registration (`/register`) or the `create-admin` CLI; an
//! admin had no way to provision, deactivate or repair an account
//! from the UI. This page provides:
//!
//! - the account list (login, display name, mail address, admin /
//!   AI flags, active state, creation date),
//! - account creation with the same validation as `/register`
//!   (login format + uniqueness, password length) plus an
//!   optional mail address and an admin flag,
//! - profile editing (display name, mail address, locale),
//! - activation / deactivation — a deactivated account cannot
//!   sign in anywhere (web session, password login, API token,
//!   git Basic auth and SSH keys all check `db::user_is_active`),
//! - admin grant / revoke, and
//! - password reset (the new password is stored only as a
//!   futsunushi hash; all of the account's sessions are dropped).
//!
//! Guards: an admin cannot deactivate or demote their own account,
//! and the last active admin cannot be deactivated or demoted.

use kunitokotachi::{Request, Response};

use crate::db;
use crate::futsunushi;
use crate::i18n;
use crate::web::{self, FormError};
use crate::AppState;

fn require_admin(state: &AppState, req: &Request) -> Result<db::User, Response> {
    let user = web::require_user(state, &req.headers)?;
    if !user.is_admin {
        return Err(web::forbidden());
    }
    Ok(user)
}

fn param_id(req: &Request) -> i64 {
    req.param("id").unwrap_or("").parse().unwrap_or(0)
}

/// Light mail-address sanity check (the same bar as the personal
/// notification settings): empty is fine, otherwise one `@` with
/// non-empty sides and no whitespace.
fn valid_email(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    match s.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty() && domain.contains('.') && !domain.starts_with('.')
        }
        None => false,
    }
}

// ---------- list page ----------

struct CreateForm {
    login: String,
    display_name: String,
    email: String,
    is_admin: bool,
}

impl Default for CreateForm {
    fn default() -> Self {
        CreateForm {
            login: String::new(),
            display_name: String::new(),
            email: String::new(),
            is_admin: false,
        }
    }
}

fn render_list_page(
    state: &AppState,
    user: &db::User,
    csrf: &str,
    errors: &[FormError],
    form: &CreateForm,
) -> Response {
    let lang = &user.locale;
    let users = {
        let conn = state.db.lock().unwrap();
        db::admin_users(&conn).unwrap_or_default()
    };
    let mut rows = String::new();
    for au in &users {
        let u = &au.user;
        let mut roles = String::new();
        if u.is_admin {
            roles.push_str(&format!(
                "<span class=\"badge\">{}</span> ",
                i18n::t(lang, "admin.users.role.admin")
            ));
        }
        if u.is_ai {
            roles.push_str(&format!(
                "<span class=\"badge\">{}</span>",
                i18n::t(lang, "admin.users.role.ai")
            ));
        }
        let status = if au.is_active {
            i18n::t(lang, "admin.users.status.active")
        } else {
            i18n::t(lang, "admin.users.status.disabled")
        };
        let self_note = if u.id == user.id {
            format!(" <small>({})</small>", i18n::t(lang, "admin.users.self"))
        } else {
            String::new()
        };
        let email = if au.email.is_empty() {
            "—".to_string()
        } else {
            web::esc(&au.email)
        };
        // Row actions: activation toggle and admin toggle are
        // one-button forms; the self / last-admin guards run on
        // the server (the buttons stay visible so the guard
        // message can explain a refusal).
        let (active_value, active_label) = if au.is_active {
            ("0", i18n::t(lang, "admin.users.disable"))
        } else {
            ("1", i18n::t(lang, "admin.users.enable"))
        };
        let (admin_value, admin_label) = if u.is_admin {
            ("0", i18n::t(lang, "admin.users.revoke_admin"))
        } else {
            ("1", i18n::t(lang, "admin.users.grant_admin"))
        };
        rows.push_str(&format!(
            "<tr><td>{login}{self_note}</td><td>{display}</td><td>{email}</td>\
             <td>{roles}</td><td>{status}</td><td>{created}</td>\
             <td class=\"row-actions\">\
             <a class=\"btn\" href=\"/admin/users/{id}/edit\">{edit}</a> \
             <form method=\"post\" action=\"/admin/users/{id}/active\" class=\"inline-form\">\
             {csrf}<input type=\"hidden\" name=\"active\" value=\"{active_value}\">\
             <button type=\"submit\">{active_label}</button></form> \
             <form method=\"post\" action=\"/admin/users/{id}/admin\" class=\"inline-form\">\
             {csrf}<input type=\"hidden\" name=\"is_admin\" value=\"{admin_value}\">\
             <button type=\"submit\">{admin_label}</button></form></td></tr>",
            login = web::esc(&u.login),
            self_note = self_note,
            display = web::esc(&u.display_name),
            email = email,
            roles = roles,
            status = status,
            created = web::fmt_ts(au.created_at),
            id = u.id,
            edit = i18n::t(lang, "common.edit"),
            csrf = web::csrf_field(csrf),
            active_value = active_value,
            active_label = active_label,
            admin_value = admin_value,
            admin_label = admin_label,
        ));
    }
    let admin_checked = if form.is_admin { " checked" } else { "" };
    let crumbs = web::root_crumbs(
        lang,
        vec![(i18n::t(lang, "nav.admin_users"), "/admin/users".to_string())],
    );
    let body = format!(
        "{crumbs}<h1>{title}</h1><p>{note}</p>{err}\
         <h2>{add_heading}</h2>\
         <form method=\"post\" action=\"/admin/users\" class=\"vform\">{csrf}\
         <p><label>{login_label}<br><input id=\"field-login\" name=\"login\" required value=\"{login}\"></label>{login_err}</p>\
         <p><label>{display_label} <span class=\"opt\">{optional}</span><br><input name=\"display_name\" value=\"{display}\"></label></p>\
         <p><label>{email_label} <span class=\"opt\">{optional}</span><br><input type=\"email\" name=\"email\" value=\"{email}\"></label>{email_err}</p>\
         <p><label>{password_label}<br><input type=\"password\" id=\"field-password\" name=\"password\" required></label>{password_err}</p>\
         <p><label><input type=\"checkbox\" name=\"is_admin\" value=\"1\"{admin_checked}> {is_admin_label}</label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{add_label}</button></p></form>\
         <h2>{list_heading}</h2>\
         <div class=\"tbl-wrap\"><table class=\"list\">\
         <tr><th>{col_login}</th><th>{col_display}</th><th>{col_email}</th>\
         <th>{col_roles}</th><th>{col_status}</th><th>{col_created}</th><th></th></tr>\
         {rows}</table></div>",
        crumbs = crumbs,
        title = i18n::t(lang, "admin.users.title"),
        note = i18n::t(lang, "admin.users.note"),
        err = web::error_summary(lang, errors),
        add_heading = i18n::t(lang, "admin.users.add_heading"),
        csrf = web::csrf_field(csrf),
        login_label = i18n::t(lang, "admin.users.login"),
        login = web::esc(&form.login),
        login_err = web::field_error(errors, "login"),
        display_label = i18n::t(lang, "admin.users.display_name"),
        optional = i18n::t(lang, "common.optional"),
        display = web::esc(&form.display_name),
        email_label = i18n::t(lang, "admin.users.email"),
        email = web::esc(&form.email),
        email_err = web::field_error(errors, "email"),
        password_label = i18n::t(lang, "admin.users.password"),
        password_err = web::field_error(errors, "password"),
        admin_checked = admin_checked,
        is_admin_label = i18n::t(lang, "admin.users.is_admin"),
        add_label = i18n::t(lang, "admin.users.add"),
        list_heading = i18n::t(lang, "admin.users.list_heading"),
        col_login = i18n::t(lang, "admin.users.col.login"),
        col_display = i18n::t(lang, "admin.users.col.display_name"),
        col_email = i18n::t(lang, "admin.users.col.email"),
        col_roles = i18n::t(lang, "admin.users.col.roles"),
        col_status = i18n::t(lang, "admin.users.col.status"),
        col_created = i18n::t(lang, "admin.users.col.created"),
        rows = rows,
    );
    let title = i18n::t(lang, "admin.users.title");
    web::page(&title, Some(user), csrf, &body)
}

pub async fn admin_users_page(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    render_list_page(&state, &user, &csrf, &[], &CreateForm::default())
}

pub async fn admin_users_create(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let lang = user.locale.clone();
    let csrf = futsunushi::csrf_token(&req.headers);
    let kept = CreateForm {
        login: web::field(&form, "login").trim().to_string(),
        display_name: web::field(&form, "display_name"),
        email: web::field(&form, "email").trim().to_string(),
        is_admin: web::field(&form, "is_admin") == "1",
    };
    let password = web::field(&form, "password");
    // The same validation as self-registration (web::register_submit).
    let mut errors: Vec<FormError> = Vec::new();
    if !futsunushi::valid_slug(&kept.login)
        || futsunushi::RESERVED_KEYS.contains(&kept.login.as_str())
    {
        errors.push(FormError::field(
            "login",
            i18n::t(&lang, "admin.users.error.login_format"),
        ));
    }
    if password.len() < 8 {
        errors.push(FormError::field(
            "password",
            i18n::t(&lang, "admin.users.error.password_short"),
        ));
    }
    if !valid_email(&kept.email) {
        errors.push(FormError::field(
            "email",
            i18n::t(&lang, "admin.users.error.email_format"),
        ));
    }
    if !errors.is_empty() {
        return render_list_page(&state, &user, &csrf, &errors, &kept);
    }
    let hash = match futsunushi::hash_password(&password) {
        Ok(h) => h,
        Err(_) => {
            return render_list_page(
                &state,
                &user,
                &csrf,
                &[FormError::global(i18n::t(&lang, "register.error.hash"))],
                &kept,
            )
        }
    };
    let display = if kept.display_name.trim().is_empty() {
        kept.login.clone()
    } else {
        kept.display_name.trim().to_string()
    };
    // The uniqueness check and the insert run under separate
    // short locks: render_list_page locks the DB itself, so no
    // guard may be alive when it is called.
    let exists = {
        let conn = state.db.lock().unwrap();
        db::user_by_login(&conn, &kept.login).ok().flatten().is_some()
    };
    if exists {
        return render_list_page(
            &state,
            &user,
            &csrf,
            &[FormError::field(
                "login",
                i18n::t(&lang, "admin.users.error.login_taken"),
            )],
            &kept,
        );
    }
    let created = {
        let conn = state.db.lock().unwrap();
        match db::create_user(&conn, &kept.login, &display, &hash, kept.is_admin) {
            Ok(id) => {
                // Forced password change:
                // while the site setting is on, an account created
                // here with an admin-chosen initial password must
                // replace it at its first web login.
                let _ = db::flag_password_change_if_enforced(&conn, id, false);
                if !kept.email.is_empty() {
                    // The mail address is the notification
                    // address; mail delivery itself stays opt-in
                    // (the account owner enables it in settings).
                    let _ = db::set_notification_prefs(&conn, id, &kept.email, false);
                }
                Ok(id)
            }
            Err(e) => Err(e),
        }
    };
    match created {
        Ok(_) => web::redirect("/admin/users"),
        Err(_) => render_list_page(
            &state,
            &user,
            &csrf,
            &[FormError::global(i18n::t(
                &lang,
                "admin.users.error.create_failed",
            ))],
            &kept,
        ),
    }
}

// ---------- edit page ----------

struct EditForm {
    display_name: String,
    email: String,
    locale: String,
}

fn render_edit_page(
    user: &db::User,
    csrf: &str,
    target: &db::User,
    errors: &[FormError],
    form: &EditForm,
) -> Response {
    let lang = &user.locale;
    let ja_sel = if form.locale == "ja" { " selected" } else { "" };
    let en_sel = if form.locale == "en" { " selected" } else { "" };
    let id = target.id;
    let crumbs = web::root_crumbs(
        lang,
        vec![
            (i18n::t(lang, "nav.admin_users"), "/admin/users".to_string()),
            (
                i18n::tf(lang, "admin.users.edit.title", &[("login", &target.login)]),
                format!("/admin/users/{id}/edit"),
            ),
        ],
    );
    let body = format!(
        "{crumbs}<h1>{heading}</h1>{err}\
         <form method=\"post\" action=\"/admin/users/{id}\" class=\"vform\">{csrf}\
         <fieldset><legend>{profile_legend}</legend>\
         <p><label>{display_label}<br><input id=\"field-display_name\" name=\"display_name\" required value=\"{display}\"></label>{display_err}</p>\
         <p><label>{email_label} <span class=\"opt\">{optional}</span><br><input type=\"email\" name=\"email\" value=\"{email}\"></label>{email_err}</p>\
         <p><label>{locale_label} <select name=\"locale\">\
         <option value=\"ja\"{ja_sel}>{ja_label}</option>\
         <option value=\"en\"{en_sel}>English</option></select></label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{save}</button></p></fieldset></form>\
         <form method=\"post\" action=\"/admin/users/{id}/password\" class=\"vform\">{csrf}\
         <fieldset><legend>{password_legend}</legend>\
         <p><label>{password_label}<br><input type=\"password\" id=\"field-password\" name=\"password\" required></label>{password_err}</p>\
         <p><small>{password_note}</small></p>\
         <p><button type=\"submit\">{password_submit}</button></p></fieldset></form>\
         <p><a href=\"/admin/users\">{back}</a></p>",
        crumbs = crumbs,
        heading = i18n::tf(lang, "admin.users.edit.title", &[("login", &target.login)]),
        err = web::error_summary(lang, errors),
        id = id,
        csrf = web::csrf_field(csrf),
        profile_legend = i18n::t(lang, "admin.users.profile.legend"),
        display_label = i18n::t(lang, "admin.users.display_name"),
        display = web::esc(&form.display_name),
        display_err = web::field_error(errors, "display_name"),
        email_label = i18n::t(lang, "admin.users.email"),
        optional = i18n::t(lang, "common.optional"),
        email = web::esc(&form.email),
        email_err = web::field_error(errors, "email"),
        locale_label = i18n::t(lang, "admin.users.locale"),
        ja_sel = ja_sel,
        ja_label = i18n::t(lang, "settings.language.ja"),
        en_sel = en_sel,
        save = i18n::t(lang, "common.save"),
        password_legend = i18n::t(lang, "admin.users.password.legend"),
        password_label = i18n::t(lang, "admin.users.password.new"),
        password_err = web::field_error(errors, "password"),
        password_note = i18n::t(lang, "admin.users.password.note"),
        password_submit = i18n::t(lang, "admin.users.password.submit"),
        back = i18n::t(lang, "admin.users.back"),
    );
    let title = i18n::tf(lang, "admin.users.edit.title", &[("login", &target.login)]);
    web::page(&title, Some(user), csrf, &body)
}

fn load_target(state: &AppState, id: i64) -> Option<db::User> {
    let conn = state.db.lock().unwrap();
    db::user_by_id(&conn, id).ok().flatten()
}

fn target_or_404(state: &AppState, id: i64) -> Result<db::User, Response> {
    load_target(state, id).ok_or_else(web::not_found)
}

pub async fn admin_user_edit_page(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let target = match target_or_404(&state, param_id(&req)) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let email = {
        let conn = state.db.lock().unwrap();
        db::notification_prefs(&conn, target.id)
            .map(|p| p.email)
            .unwrap_or_default()
    };
    let form = EditForm {
        display_name: target.display_name.clone(),
        email,
        locale: target.locale.clone(),
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    render_edit_page(&user, &csrf, &target, &[], &form)
}

pub async fn admin_user_update(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let target = match target_or_404(&state, param_id(&req)) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let lang = user.locale.clone();
    let csrf = futsunushi::csrf_token(&req.headers);
    let kept = EditForm {
        display_name: web::field(&form, "display_name"),
        email: web::field(&form, "email").trim().to_string(),
        locale: web::field(&form, "locale"),
    };
    if kept.locale != "ja" && kept.locale != "en" {
        return web::forbidden();
    }
    let mut errors: Vec<FormError> = Vec::new();
    if kept.display_name.trim().is_empty() {
        errors.push(FormError::field(
            "display_name",
            i18n::t(&lang, "admin.users.error.display_name_required"),
        ));
    }
    if !valid_email(&kept.email) {
        errors.push(FormError::field(
            "email",
            i18n::t(&lang, "admin.users.error.email_format"),
        ));
    }
    if !errors.is_empty() {
        return render_edit_page(&user, &csrf, &target, &errors, &kept);
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::update_user_profile(
            &conn,
            target.id,
            kept.display_name.trim(),
            &kept.locale,
        );
        // Keep the owner's mail opt-in as it was; only the
        // address itself is edited here.
        let mail_enabled = db::notification_prefs(&conn, target.id)
            .map(|p| p.mail_enabled)
            .unwrap_or(false);
        let _ = db::set_notification_prefs(&conn, target.id, &kept.email, mail_enabled);
    }
    web::redirect("/admin/users")
}

pub async fn admin_user_password(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let target = match target_or_404(&state, param_id(&req)) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let lang = user.locale.clone();
    let csrf = futsunushi::csrf_token(&req.headers);
    let password = web::field(&form, "password");
    let back = |errors: Vec<FormError>| {
        let email = {
            let conn = state.db.lock().unwrap();
            db::notification_prefs(&conn, target.id)
                .map(|p| p.email)
                .unwrap_or_default()
        };
        let form = EditForm {
            display_name: target.display_name.clone(),
            email,
            locale: target.locale.clone(),
        };
        render_edit_page(&user, &csrf, &target, &errors, &form)
    };
    if password.len() < 8 {
        return back(vec![FormError::field(
            "password",
            i18n::t(&lang, "admin.users.error.password_short"),
        )]);
    }
    let hash = match futsunushi::hash_password(&password) {
        Ok(h) => h,
        Err(_) => {
            return back(vec![FormError::global(i18n::t(&lang, "register.error.hash"))])
        }
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_user_password(&conn, target.id, &hash);
        // A reset signs the account out everywhere; when an admin
        // resets their own password here, their current session is
        // kept (the /settings/password rule).
        if target.id == user.id {
            let keep = futsunushi::cookie_value(&req.headers, futsunushi::SESSION_COOKIE)
                .map(|raw| futsunushi::sha256_hex(&raw))
                .unwrap_or_default();
            let _ = db::delete_user_sessions_except(&conn, target.id, &keep);
        } else {
            let _ = db::delete_all_user_sessions(&conn, target.id);
        }
    }
    web::redirect("/admin/users")
}

// ---------- activation / admin flag ----------

/// Shared refusal rendering for the two guarded toggles: back to
/// the list with the reason as a global error.
fn render_list_error(state: &AppState, user: &db::User, req: &Request, msg: String) -> Response {
    let csrf = futsunushi::csrf_token(&req.headers);
    render_list_page(
        state,
        user,
        &csrf,
        &[FormError::global(msg)],
        &CreateForm::default(),
    )
}

pub async fn admin_user_active(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let target = match target_or_404(&state, param_id(&req)) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let lang = user.locale.clone();
    let activate = web::field(&form, "active") == "1";
    if !activate {
        if target.id == user.id {
            let msg = i18n::t(&lang, "admin.users.error.self_disable");
            return render_list_error(&state, &user, &req, msg);
        }
        if target.is_admin {
            let count = {
                let conn = state.db.lock().unwrap();
                db::active_admin_count(&conn).unwrap_or(0)
            };
            if count <= 1 {
                let msg = i18n::t(&lang, "admin.users.error.last_admin");
                return render_list_error(&state, &user, &req, msg);
            }
        }
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_user_active(&conn, target.id, activate);
        if !activate {
            // Deactivation is effective immediately, sessions
            // included (current_user also refuses disabled
            // accounts, this is the belt-and-braces half).
            let _ = db::delete_all_user_sessions(&conn, target.id);
        }
    }
    web::redirect("/admin/users")
}

pub async fn admin_user_admin(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let target = match target_or_404(&state, param_id(&req)) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let lang = user.locale.clone();
    let grant = web::field(&form, "is_admin") == "1";
    if !grant {
        if target.id == user.id {
            let msg = i18n::t(&lang, "admin.users.error.self_demote");
            return render_list_error(&state, &user, &req, msg);
        }
        let count = {
            let conn = state.db.lock().unwrap();
            db::active_admin_count(&conn).unwrap_or(0)
        };
        // Only an *active* admin's demotion can endanger the last
        // admin; demoting an already-disabled admin changes no
        // one's ability to sign in.
        let target_active = {
            let conn = state.db.lock().unwrap();
            db::user_is_active(&conn, target.id).unwrap_or(false)
        };
        if target.is_admin && target_active && count <= 1 {
            let msg = i18n::t(&lang, "admin.users.error.last_admin");
            return render_list_error(&state, &user, &req, msg);
        }
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_user_admin_flag(&conn, target.id, grant);
    }
    web::redirect("/admin/users")
}
