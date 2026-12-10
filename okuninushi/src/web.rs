//! Server-side rendered web UI (DESIGN.md section 8):
//! dashboard, auth pages, project CRUD, repository browser, token settings.
//!
//! HTML is built with string templates plus a strict escaping helper
//! (instead of askama) to keep the dependency tree small; every piece of
//! user- or git-supplied text goes through `esc`.
//!
//! Handlers use the in-house kunitokotachi framework: each takes
//! `(AppState, kunitokotachi::Request)` and returns `kunitokotachi::Response`.

use kunitokotachi::{Headers, Request, Response};
use std::collections::{HashMap, HashSet};

use crate::futsunushi;
use crate::db::{self, Project, Repository, User};
use crate::git_ops;
use crate::i18n;
use crate::AppState;

// ---------- small helpers ----------

pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// The "display name (login)" user label omits a redundant login.
/// Display names default to the login
/// (registration / create-admin), and the bootstrap admin's display
/// name even embeds it ("admin (admin)"), so the plain
/// `"{display} ({login})"` format printed the same value two or
/// three times ("admin (admin) (admin)" in the header). When the
/// display name IS the login — or is exactly "login (login)" —
/// the login is shown once; every other name keeps the
/// "display (login)" form.
pub(crate) fn user_label_text(display_name: &str, login: &str) -> String {
    let display = display_name.trim();
    if display.is_empty() || display == login {
        return login.to_string();
    }
    if let Some(head) = display.strip_suffix(&format!(" ({login})")) {
        if head == login {
            return login.to_string();
        }
    }
    format!("{display} ({login})")
}

pub(crate) fn url_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || "-._~".contains(c) || (keep_slash && c == '/') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Format a unix timestamp for display in the current display
/// time zone: "YYYY-MM-DD HH:MM JST" for a
/// Japan-time viewer, "YYYY-MM-DD HH:MM UTC" when nothing is
/// configured (the historical format). The stored value stays a
/// Unix timestamp; only the rendering shifts (see tz.rs).
pub fn fmt_ts(ts: i64) -> String {
    crate::tz::current_tz().format(ts)
}

/// Relative time for list rows (GitHub-style "3 hours ago"),
/// falling back to the absolute date past ~30 days. Used by the
/// repository browser's commit bar and per-entry commit cells.
pub fn fmt_ago(lang: &str, ts: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = now.saturating_sub(ts);
    let n = |count: i64, key: &str| {
        i18n::tf(lang, key, &[("count", &count.to_string())])
    };
    if diff < 60 {
        i18n::t(lang, "time.ago.now")
    } else if diff < 3600 {
        n(diff / 60, "time.ago.minutes")
    } else if diff < 86_400 {
        n(diff / 3600, "time.ago.hours")
    } else if diff < 86_400 * 30 {
        n(diff / 86_400, "time.ago.days")
    } else if diff < 86_400 * 365 {
        n(diff / (86_400 * 30), "time.ago.months")
    } else {
        n(diff / (86_400 * 365), "time.ago.years")
    }
}



/// ISO 8601 (UTC) rendering of a unix timestamp, for the API's
/// `*_iso` companion fields. The unix
/// seconds fields stay as they are for compatibility; the ISO form
/// rides alongside so API consumers can read the time directly.
pub fn fmt_iso(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        m,
        d,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// JSON fragment for an ISO companion field: `"name_iso":"..."`, or
/// `"name_iso":null` for an unset (0) timestamp.
pub fn iso_field(name: &str, ts: i64) -> String {
    if ts > 0 {
        format!(",\"{name}_iso\":\"{}\"", fmt_iso(ts))
    } else {
        format!(",\"{name}_iso\":null")
    }
}

/// UI language for a page: the signed-in user's setting, else Japanese.
pub(crate) fn lang_of(user: Option<&User>) -> String {
    user.map(|u| u.locale.clone())
        .unwrap_or_else(|| "ja".to_string())
}

/// Breadcrumb trail (Pajamas Breadcrumb / Primer Breadcrumbs,
/// studied in internal UI/UX notes): a `nav` landmark
/// wrapping an ordered list, the separator drawn by CSS, and the
/// last item rendered as a link with `aria-current="page"`
/// (Pajamas keeps the last item a link so it stays in the focus
/// order and yields a pristine page URL). Items are (label, url)
/// pairs; both are escaped here, so callers pass raw text.
pub(crate) fn crumbs_html(lang: &str, items: Vec<(String, String)>) -> String {
    let mut out = format!(
        "<nav class=\"crumbs\" aria-label=\"{}\"><ol>",
        esc(&i18n::t(lang, "nav.breadcrumb"))
    );
    let last = items.len().saturating_sub(1);
    for (i, (label, url)) in items.into_iter().enumerate() {
        if i == last {
            out.push_str(&format!(
                "<li><a href=\"{}\" aria-current=\"page\">{}</a></li>",
                esc(&url),
                esc(&label)
            ));
        } else {
            out.push_str(&format!(
                "<li><a href=\"{}\">{}</a></li>",
                esc(&url),
                esc(&label)
            ));
        }
    }
    out.push_str("</ol></nav>");
    out
}

/// Breadcrumbs for a user-level page: the project list is the root
/// （プロジェクト / tail…).
pub(crate) fn root_crumbs(lang: &str, tail: Vec<(String, String)>) -> String {
    let mut items = vec![(i18n::t(lang, "nav.projects"), "/".to_string())];
    items.extend(tail);
    crumbs_html(lang, items)
}

/// Breadcrumbs inside a project （プロジェクト / {project} / tail…).
pub(crate) fn project_crumbs(
    lang: &str,
    project: &Project,
    tail: Vec<(String, String)>,
) -> String {
    let mut items = vec![
        (i18n::t(lang, "nav.projects"), "/".to_string()),
        (project.name.clone(), format!("/{}", project.key)),
    ];
    items.extend(tail);
    crumbs_html(lang, items)
}

/// The numbers and landing target the project sidebar needs:
/// the open issue count, the project-wide open PR count, and
/// where the Repositories item lands (the first repository, like
/// GitLab's Code → Repository; the overview's repository table
/// anchor while the project has none). Computed from a held
/// connection so callers that already hold the DB lock can build
/// the sidebar without re-locking.
pub(crate) fn project_tab_data(
    conn: &db::Connection,
    project: &Project,
) -> (i64, i64, String) {
    let open_issues = db::issue_counts(conn, project.id)
        .map(|c| c.1)
        .unwrap_or(0);
    let repos = db::repos_for_project(conn, project.id).unwrap_or_default();
    let mut open_prs: i64 = 0;
    for r in &repos {
        open_prs += db::list_pull_requests(conn, r.id, Some("open"))
            .map(|v| v.len() as i64)
            .unwrap_or(0);
    }
    let repos_href = match repos.first() {
        Some(r) => format!("/{}/{}", project.key, r.name),
        None => format!("/{}#repos", project.key),
    };
    (open_issues, open_prs, repos_href)
}

/// Project sidebar navigation: the project name as a heading
/// linking to the project overview, followed by the section
/// items in work-flow order, rendered as a vertical `nav.pnav`
/// for the layout sidebar. The current section carries
/// `aria-current="page"`. Issues and Repositories carry counter
/// pills: open issues on Issues, and the open PR total on
/// Repositories. Settings is shown to project admins only.
/// `active` is one of "overview" / "issues" / "board" /
/// "gantt" / "repos" / "pipelines" / "wiki" / "kb" / "time" /
/// "settings", or "" for pages that belong to no section (search).
pub(crate) fn project_sidebar_html(
    lang: &str,
    project: &Project,
    role: &str,
    active: &str,
    open_issues: i64,
    open_prs: i64,
    repos_href: &str,
) -> String {
    let key = esc(&project.key);
    let item = |id: &str, href: &str, label: String, count: Option<i64>| -> String {
        let (cls, cur) = if id == active {
            (" class=\"active\"", " aria-current=\"page\"")
        } else {
            ("", "")
        };
        let pill = count
            .map(|n| format!(" <span class=\"kb-count\">{n}</span>"))
            .unwrap_or_default();
        format!(
            "<a href=\"{}\"{}{}>{}{}</a>",
            esc(href),
            cls,
            cur,
            esc(&label),
            pill
        )
    };
    let mut out = format!(
        "<div class=\"pnav-head\"><a href=\"/{}\">{}</a></div>",
        key,
        esc(&project.name)
    );
    out.push_str(&format!(
        "<nav class=\"pnav\" aria-label=\"{}\">",
        esc(&i18n::t(lang, "nav.project_menu"))
    ));
    out.push_str(&item(
        "overview",
        &format!("/{key}"),
        i18n::t(lang, "project.tab.overview"),
        None,
    ));
    out.push_str(&item(
        "issues",
        &format!("/{key}/issues"),
        i18n::t(lang, "project.issues"),
        Some(open_issues),
    ));
    out.push_str(&item(
        "board",
        &format!("/{key}/board"),
        i18n::t(lang, "project.board"),
        None,
    ));
    out.push_str(&item(
        "gantt",
        &format!("/{key}/gantt"),
        i18n::t(lang, "project.gantt"),
        None,
    ));
    out.push_str(&item(
        "milestones",
        &format!("/{key}/milestones"),
        i18n::t(lang, "milestone.title"),
        None,
    ));
    out.push_str(&item(
        "repos",
        repos_href,
        i18n::t(lang, "project.repos"),
        Some(open_prs),
    ));
    out.push_str(&item(
        "pipelines",
        &format!("/{key}/pipelines"),
        i18n::t(lang, "ci.title"),
        None,
    ));
    out.push_str(&item(
        "wiki",
        &format!("/{key}/wiki"),
        "Wiki".to_string(),
        None,
    ));
    out.push_str(&item(
        "kb",
        &format!("/{key}/kb"),
        i18n::t(lang, "nav.kb"),
        None,
    ));
    out.push_str(&item(
        "time",
        &format!("/{key}/time_entries"),
        i18n::t(lang, "project.time_report"),
        None,
    ));
    if role == "admin" {
        out.push_str(&item(
            "settings",
            &format!("/{key}/settings"),
            i18n::t(lang, "nav.settings"),
            None,
        ));
    }
    out.push_str("</nav>");
    out
}

/// `project_sidebar_html` with the counts gathered under a fresh
/// lock. Callers already holding the DB lock must use
/// `project_tab_data` + `project_sidebar_html` instead (the lock is
/// not reentrant).
pub(crate) fn project_sidebar(
    state: &AppState,
    lang: &str,
    project: &Project,
    role: &str,
    active: &str,
) -> String {
    let (open_issues, open_prs, repos_href) = {
        let conn = state.db.lock().unwrap();
        project_tab_data(&conn, project)
    };
    project_sidebar_html(
        lang,
        project,
        role,
        active,
        open_issues,
        open_prs,
        &repos_href,
    )
}

fn layout(title: &str, user: Option<&User>, csrf: &str, body: &str) -> String {
    layout_in(&lang_of(user), title, user, csrf, body)
}

fn layout_in(lang: &str, title: &str, user: Option<&User>, csrf: &str, body: &str) -> String {
    layout_inner(lang, title, user, csrf, body, None)
}

/// Layout with an explicit sidebar content override: when
/// `sidebar_nav` is given it replaces the default sidebar's inner
/// content inside the same `aside.sidebar#sidenav` shell (used by
/// `page_project` with the `project_sidebar` navigation). The
/// header, global menu and content area are unchanged.
fn layout_inner(
    lang: &str,
    title: &str,
    user: Option<&User>,
    csrf: &str,
    body: &str,
    sidebar_nav: Option<String>,
) -> String {
    // GitLab-style chrome: dark top header, light left sidebar,
    // content area. All styling lives in the external stylesheet
    // (/assets/app.css, see assets.rs) — no <style> block here, so
    // the CSP needs no inline-style allowance for the design.
    let (topbar_right, sidebar, global_menu) = match user {
        Some(u) => {
            // Notification center link with the unread
            // count as a pill; the count rides on the User row the
            // session lookup filled in.
            let notif_link = if u.unread_notifications > 0 {
                format!(
                    "<a class=\"topbar-link\" href=\"/notifications\">{} \
                     <span class=\"kb-count\">{}</span></a>",
                    i18n::t(lang, "nav.notifications"),
                    u.unread_notifications
                )
            } else {
                format!(
                    "<a class=\"topbar-link\" href=\"/notifications\">{}</a>",
                    i18n::t(lang, "nav.notifications")
                )
            };
            let right = format!(
                "{}<span class=\"user-name\">{}</span>\
                 <form method=\"post\" action=\"/logout\" class=\"inline-form\">\
                 <input type=\"hidden\" name=\"csrf_token\" value=\"{}\">\
                 <button type=\"submit\">{}</button></form>",
                notif_link,
                esc(&user_label_text(&u.display_name, &u.login)),
                esc(csrf),
                i18n::t(lang, "nav.logout")
            );
            let admin_link = if u.is_admin {
                format!(
                    "<hr class=\"global-sep\"><a href=\"/admin/users\">{}</a>\
                     <a href=\"/admin/theme\">{}</a>\
                     <a href=\"/admin/holidays\">{}</a>\
                     <a href=\"/admin/runners\">{}</a>\
                     <a href=\"/admin/webhooks\">{}</a>\
                     <a href=\"/admin/site\">{}</a>\
                     <a href=\"/admin/plugins\">{}</a>\
                     <a href=\"/admin/maintenance\">{}</a>",
                    i18n::t(lang, "nav.admin_users"),
                    i18n::t(lang, "nav.admin_theme"),
                    i18n::t(lang, "nav.admin_holidays"),
                    i18n::t(lang, "nav.admin_runners"),
                    i18n::t(lang, "nav.admin_webhooks"),
                    i18n::t(lang, "nav.admin_site"),
                    i18n::t(lang, "nav.admin_plugins"),
                    i18n::t(lang, "nav.admin_maintenance")
                )
            } else {
                String::new()
            };
            // Global menu: the dropdown panel opened from the
            // header hamburger button. It aggregates the
            // user-level destinations (settings, tokens, keys,
            // admin links and logout) that used to live in the
            // sidebar, so the sidebar itself only carries the
            // primary navigation (or, on project pages, the
            // project navigation supplied by the caller).
            let global_notif = if u.unread_notifications > 0 {
                format!(
                    "<a href=\"/notifications\">{} \
                     <span class=\"kb-count\">{}</span></a>",
                    i18n::t(lang, "nav.notifications"),
                    u.unread_notifications
                )
            } else {
                format!(
                    "<a href=\"/notifications\">{}</a>",
                    i18n::t(lang, "nav.notifications")
                )
            };
            let global_menu = format!(
                "<div class=\"global-menu\" id=\"global-menu\" hidden>\
                 <div class=\"global-user\"><span class=\"global-user-name\">{}</span></div>\
                 <nav><a href=\"/\">{}</a>\
                 <a href=\"/my/board\">{}</a>{}\
                 <hr class=\"global-sep\">\
                 <a href=\"/settings\">{}</a>\
                 <a href=\"/settings/tokens\">{}</a>\
                 <a href=\"/settings/keys\">{}</a>{}\
                 <hr class=\"global-sep\">\
                 <form method=\"post\" action=\"/logout\" class=\"inline-form\">\
                 <input type=\"hidden\" name=\"csrf_token\" value=\"{}\">\
                 <button type=\"submit\">{}</button></form></nav></div>",
                esc(&user_label_text(&u.display_name, &u.login)),
                i18n::t(lang, "nav.projects"),
                i18n::t(lang, "nav.my_board"),
                global_notif,
                i18n::t(lang, "nav.settings"),
                i18n::t(lang, "nav.tokens"),
                i18n::t(lang, "nav.keys"),
                admin_link,
                esc(csrf),
                i18n::t(lang, "nav.logout")
            );
            let side = match sidebar_nav {
                Some(nav) => format!("<aside class=\"sidebar\" id=\"sidenav\">{}</aside>", nav),
                None => format!(
                    "<aside class=\"sidebar\" id=\"sidenav\"><nav>\
                     <a href=\"/\">{}</a>\
                     <a href=\"/my/board\">{}</a>\
                     <a href=\"/notifications\">{}</a>\
                     </nav></aside>",
                    i18n::t(lang, "nav.projects"),
                    i18n::t(lang, "nav.my_board"),
                    i18n::t(lang, "nav.notifications")
                ),
            };
            (right, side, global_menu)
        }
        None => (
            format!(
                "<a href=\"/login\">{}</a><a href=\"/register\">{}</a>",
                i18n::t(lang, "nav.login"),
                i18n::t(lang, "nav.register")
            ),
            match sidebar_nav {
                Some(nav) => format!("<aside class=\"sidebar\" id=\"sidenav\">{}</aside>", nav),
                None => String::new(),
            },
            String::new(),
        ),
    };
    // The active theme's stylesheet is linked after the built-in
    // one so its rules win by cascade (see themes.rs). No theme (or a
    // theme folder that has been removed) means no extra link at
    // all — the default design stands on its own.
    let theme_link = match crate::themes::active_theme_id() {
        Some(id) => format!(
            "<link rel=\"stylesheet\" href=\"/assets/themes/{}.css\">",
            esc(&id)
        ),
        None => String::new(),
    };
    // Hamburger toggle: one button in the header opens and
    // closes the global menu panel (#global-menu). The behavior
    // lives in /assets/nav.js (external file, CSP unchanged);
    // without JS the panel stays hidden and the sidebar and
    // topbar remain the navigation.
    let menu_label = esc(&i18n::t(lang, "nav.menu"));
    let (toggle, body_class, nav_script) = if user.is_some() {
        (
            format!(
                "<button type=\"button\" class=\"nav-toggle\" id=\"nav-toggle\" \
                 aria-expanded=\"false\" aria-controls=\"global-menu\" \
                 aria-label=\"{0}\" title=\"{0}\">\
                 <svg viewBox=\"0 0 16 16\" width=\"18\" height=\"18\" aria-hidden=\"true\" focusable=\"false\">\
                 <path d=\"M2 4h12M2 8h12M2 12h12\" stroke=\"currentColor\" stroke-width=\"1.6\" \
                 stroke-linecap=\"round\" fill=\"none\"/></svg></button>",
                menu_label
            ),
            " class=\"has-nav\"",
            "<script src=\"/assets/nav.js\" defer></script>\
             <script src=\"/assets/keys.js\" defer></script>",
        )
    } else {
        (String::new(), "", "")
    };
    // Keyboard shortcut help: a hidden overlay whose
    // rows are rendered server-side so the text follows the UI
    // language; /assets/keys.js only toggles its visibility.
    let kbd_help = if user.is_some() {
        let row = |keys: &str, key: &str| {
            format!(
                "<tr><td class=\"keys\">{}</td><td>{}</td></tr>",
                keys,
                esc(&i18n::t(lang, key))
            )
        };
        format!(
            "<div class=\"kbd-help\" id=\"kbd-help\" hidden role=\"dialog\" aria-modal=\"true\" \
             aria-labelledby=\"kbd-help-title\"><div class=\"kbd-help-box\">\
             <h2 id=\"kbd-help-title\">{}</h2><table>{}{}{}{}{}{}{}{}{}{}</table>\
             <p><small>{}</small></p>\
             <p><button type=\"button\" id=\"kbd-help-close\">{}</button></p>\
             </div></div>",
            esc(&i18n::t(lang, "shortcuts.help_title")),
            row("<kbd>?</kbd>", "shortcuts.open_help"),
            row("<kbd>Esc</kbd>", "shortcuts.close_help"),
            row("<kbd>g</kbd> <kbd>d</kbd>", "shortcuts.go_dashboard"),
            row("<kbd>g</kbd> <kbd>b</kbd>", "shortcuts.go_board"),
            row("<kbd>g</kbd> <kbd>s</kbd>", "shortcuts.go_settings"),
            row("<kbd>g</kbd> <kbd>i</kbd>", "shortcuts.go_issues"),
            row("<kbd>g</kbd> <kbd>k</kbd>", "shortcuts.go_kanban"),
            row("<kbd>j</kbd> / <kbd>k</kbd>", "shortcuts.list_move"),
            row("<kbd>Enter</kbd>", "shortcuts.list_open"),
            row("<kbd>u</kbd>", "shortcuts.back_to_list"),
            esc(&i18n::t(lang, "shortcuts.note")),
            esc(&i18n::t(lang, "shortcuts.help_close")),
        )
    } else {
        String::new()
    };
    format!(
        "<!DOCTYPE html>\n<html lang=\"{}\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{} · Okuninushi</title><link rel=\"stylesheet\" href=\"/assets/app.css\">\
         <link rel=\"icon\" type=\"image/png\" href=\"/assets/icon-256.png\">\
         <link rel=\"shortcut icon\" href=\"/favicon.ico\">{}</head>\
         <body{}><a class=\"skip-link\" href=\"#main\">{}</a><header class=\"topbar\">{}<a class=\"brand\" href=\"/\"><img class=\"brand-icon\" src=\"/assets/icon-256.png\" alt=\"\" width=\"24\" height=\"24\">Okuninushi</a>\
         <div class=\"topbar-right\">{}</div></header>{}\
         <div class=\"shell\">{}<main class=\"content\" id=\"main\">{}</main></div>{}{}</body></html>",
        esc(lang),
        esc(title),
        theme_link,
        body_class,
        esc(&i18n::t(lang, "nav.skip_to_content")),
        toggle,
        topbar_right,
        global_menu,
        sidebar,
        body,
        kbd_help,
        nav_script
    )
}

pub(crate) fn page(title: &str, user: Option<&User>, csrf: &str, body: &str) -> Response {
    Response::html(layout(title, user, csrf, body))
}

/// Like `page`, but with an explicit language (used for anonymous
/// pages, where the language comes from Accept-Language negotiation).
pub(crate) fn page_in(lang: &str, title: &str, user: Option<&User>, csrf: &str, body: &str) -> Response {
    Response::html(layout_in(lang, title, user, csrf, body))
}

/// Like `page`, but with the layout sidebar replaced by project
/// navigation. Callers build `sidebar_nav` with `project_sidebar`
/// and pass it in, e.g.
/// `page_project(title, Some(&user), &csrf, &body, project_sidebar(state, lang, &project, &role, "issues"))`.
pub(crate) fn page_project(
    title: &str,
    user: Option<&User>,
    csrf: &str,
    body: &str,
    sidebar_nav: String,
) -> Response {
    Response::html(layout_inner(
        &lang_of(user),
        title,
        user,
        csrf,
        body,
        Some(sidebar_nav),
    ))
}

pub(crate) fn redirect(to: &str) -> Response {
    Response::redirect(to)
}

pub(crate) fn require_user(state: &AppState, headers: &Headers) -> Result<User, Response> {
    futsunushi::current_user(state, headers).ok_or_else(|| redirect("/login"))
}

pub(crate) fn forbidden() -> Response {
    Response::text(403, "forbidden")
}

pub(crate) fn not_found() -> Response {
    Response::text(404, "not found")
}

pub(crate) fn csrf_field(csrf: &str) -> String {
    format!("<input type=\"hidden\" name=\"csrf_token\" value=\"{}\">", esc(csrf))
}

/// Read one form field (missing fields become empty strings, mirroring
/// how the old serde form structs treated absent optional inputs).
pub(crate) fn field(form: &HashMap<String, String>, name: &str) -> String {
    form.get(name).cloned().unwrap_or_default()
}

// ---------- form validation errors ----------
//
// Validation no longer stops at the first failure or drops the
// submitted input: handlers collect every error as a `FormError`,
// re-render the form with the submitted values restored, and put an
// error summary at the top (the Redmine #errorExplanation pattern,
// studied in internal UI/UX notes). A field-bound error
// also renders inline, directly under its control (the Pajamas
// convention), and the summary entry links to the control through
// its `id="field-<name>"` anchor. Password fields are the one
// exception to value restoration: they are never re-filled.

/// One validation failure. `field` is the form control's name (the
/// control carries `id="field-<name>"`), or None for a form-wide
/// problem that belongs to no single control.
#[derive(Clone, Debug)]
pub(crate) struct FormError {
    pub field: Option<String>,
    pub message: String,
}

impl FormError {
    pub(crate) fn field(name: impl Into<String>, message: String) -> Self {
        FormError {
            field: Some(name.into()),
            message,
        }
    }

    pub(crate) fn global(message: String) -> Self {
        FormError {
            field: None,
            message,
        }
    }
}

/// The summary box listing every error at the top of a re-rendered
/// form. Empty when there is nothing to report.
pub(crate) fn error_summary(lang: &str, errors: &[FormError]) -> String {
    if errors.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "<div class=\"error-summary\" role=\"alert\"><p>{}</p><ul>",
        esc(&i18n::tf(
            lang,
            "form.error_summary_heading",
            &[("count", &errors.len().to_string())]
        ))
    );
    for e in errors {
        match &e.field {
            Some(name) => out.push_str(&format!(
                "<li><a href=\"#field-{}\">{}</a></li>",
                name,
                esc(&e.message)
            )),
            None => out.push_str(&format!("<li>{}</li>", esc(&e.message))),
        }
    }
    out.push_str("</ul></div>");
    out
}

/// The inline message rendered under one control ("" when that
/// control has no error). Only the first error per field is shown
/// inline; the summary lists them all.
pub(crate) fn field_error(errors: &[FormError], name: &str) -> String {
    match errors.iter().find(|e| e.field.as_deref() == Some(name)) {
        Some(e) => format!(
            "<span class=\"field-error\">{}</span>",
            esc(&e.message)
        ),
        None => String::new(),
    }
}

// ---------- auth pages ----------

fn login_form(lang: &str, csrf: &str, error: Option<&str>, login_value: &str) -> String {
    let err = match error {
        Some(msg) => format!("<p class=\"err\" role=\"alert\">{}</p>", esc(msg)),
        None => String::new(),
    };
    // On a failed sign-in the login ID is kept; the
    // password is never re-filled.
    format!(
        "<div class=\"auth-card\"><h1>{}</h1>{}<form method=\"post\" action=\"/login\" class=\"vform\">{}\
         <p><label>{}<br><input id=\"field-login\" name=\"login\" required value=\"{}\"></label></p>\
         <p><label>{}<br><input type=\"password\" name=\"password\" required></label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form></div>",
        i18n::t(lang, "login.title"),
        err,
        csrf_field(csrf),
        i18n::t(lang, "login.id"),
        esc(login_value),
        i18n::t(lang, "login.password"),
        i18n::t(lang, "login.submit")
    )
}

pub async fn login_page(state: AppState, req: Request) -> Response {
    if futsunushi::current_user(&state, &req.headers).is_some() {
        return redirect("/");
    }
    let lang = i18n::negotiate(req.headers.get("accept-language"));
    let csrf = futsunushi::csrf_token(&req.headers);
    let body = login_form(&lang, &csrf, None, "");
    let title = i18n::t(&lang, "login.title");
    page_in(&lang, &title, None, &csrf, &body)
}

pub async fn login_submit(state: AppState, req: Request) -> Response {
    let form = req.form();
    let csrf_token = field(&form, "csrf_token");
    if !futsunushi::csrf_valid(&req.headers, &csrf_token) {
        return forbidden();
    }
    // Rate-limit by the real client IP: behind a trusted proxy this
    // is the X-Forwarded-For tail, not the proxy's own address
    // (docs/security.md R-1).
    let ip = futsunushi::client_ip(&state, &req);
    if state.limiter.is_blocked(&ip) {
        let lang = i18n::negotiate(req.headers.get("accept-language"));
        return Response::text(429, &i18n::t(&lang, "login.rate_limited"));
    }
    let login = field(&form, "login");
    let password = field(&form, "password");
    let user = {
        let conn = state.db.lock().unwrap();
        db::user_by_login(&conn, login.trim()).ok().flatten()
    };
    let ok = match &user {
        Some(u) => futsunushi::verify_password(&password, &u.password_hash),
        None => false,
    };
    if !ok {
        state.limiter.record_failure(&ip);
        let lang = i18n::negotiate(req.headers.get("accept-language"));
        let csrf = futsunushi::csrf_token(&req.headers);
        let msg = i18n::t(&lang, "login.error.invalid");
        let body = login_form(&lang, &csrf, Some(&msg), login.trim());
        let title = i18n::t(&lang, "login.title");
        return page_in(&lang, &title, None, &csrf, &body);
    }
    state.limiter.clear(&ip);
    let user = user.unwrap();
    // Disabled accounts: the password matched, but a
    // site admin has deactivated the account — no session and no
    // TOTP challenge is issued.
    let active = {
        let conn = state.db.lock().unwrap();
        db::user_is_active(&conn, user.id).unwrap_or(false)
    };
    if !active {
        let lang = i18n::negotiate(req.headers.get("accept-language"));
        let csrf = futsunushi::csrf_token(&req.headers);
        let msg = i18n::t(&lang, "login.error.disabled");
        let body = login_form(&lang, &csrf, Some(&msg), login.trim());
        let title = i18n::t(&lang, "login.title");
        return page_in(&lang, &title, None, &csrf, &body);
    }
    // Two-factor auth: accounts with a confirmed TOTP
    // enrollment get a short-lived login challenge instead of a
    // session; the session is issued by POST /login/totp.
    let totp_on = {
        let conn = state.db.lock().unwrap();
        db::totp_enabled(&conn, user.id).unwrap_or(false)
    };
    if totp_on {
        return crate::futsunushi_totp::begin_challenge(&state, &req, &user);
    }
    let raw = futsunushi::random_token();
    {
        let conn = state.db.lock().unwrap();
        let _ = db::create_session(&conn, &futsunushi::sha256_hex(&raw), user.id, futsunushi::SESSION_TTL_SECS);
    }
    let secure = futsunushi::request_is_https(&state, &req);
    Response::redirect("/")
        .append_header("set-cookie", &futsunushi::session_cookie_header(&raw, secure))
}

/// The registration form, shared by the fresh page and the
/// validation failure re-render. The login ID and display name are
/// kept; the password is never re-filled.
fn register_form(
    lang: &str,
    csrf: &str,
    login_value: &str,
    display_name_value: &str,
    errors: &[FormError],
) -> String {
    format!(
        "<div class=\"auth-card\"><h1>{}</h1>{}<form method=\"post\" action=\"/register\" class=\"vform\">{}\
         <p><label>{}<br><input id=\"field-login\" name=\"login\" required value=\"{}\"></label>{}</p>\
         <p><label>{} <span class=\"opt\">{}</span><br><input name=\"display_name\" value=\"{}\"></label></p>\
         <p><label>{}<br><input type=\"password\" id=\"field-password\" name=\"password\" required></label>{}</p>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form></div>",
        i18n::t(lang, "register.title"),
        error_summary(lang, errors),
        csrf_field(csrf),
        i18n::t(lang, "register.id_hint"),
        esc(login_value),
        field_error(errors, "login"),
        i18n::t(lang, "register.display_name"),
        i18n::t(lang, "common.optional"),
        esc(display_name_value),
        i18n::t(lang, "register.password_hint"),
        field_error(errors, "password"),
        i18n::t(lang, "register.submit")
    )
}

/// The polite refusal shown when registration is closed by the
/// site setting: unlike the environment kill switch
/// (which keeps the historical 404), a closed-by-admin registration
/// explains itself.
fn register_closed_page(lang: &str, csrf: &str) -> Response {
    let body = format!(
        "<div class=\"auth-card\"><h1>{}</h1><p>{}</p>\
         <p><a href=\"/login\">{}</a></p></div>",
        i18n::t(lang, "register.title"),
        i18n::t(lang, "register.closed"),
        i18n::t(lang, "login.title")
    );
    let title = i18n::t(lang, "register.title");
    page_in(lang, &title, None, csrf, &body)
}

/// Registration is open only when the environment allows it AND
/// the site setting has not closed it.
fn registration_open(state: &AppState) -> bool {
    if !state.config.allow_registration {
        return false;
    }
    let conn = state.db.lock().unwrap();
    db::registration_open(&conn).unwrap_or(true)
}

pub async fn register_page(state: AppState, req: Request) -> Response {
    if !state.config.allow_registration {
        return not_found();
    }
    let lang = i18n::negotiate(req.headers.get("accept-language"));
    let csrf = futsunushi::csrf_token(&req.headers);
    if !registration_open(&state) {
        return register_closed_page(&lang, &csrf);
    }
    let body = register_form(&lang, &csrf, "", "", &[]);
    let title = i18n::t(&lang, "register.title");
    page_in(&lang, &title, None, &csrf, &body)
}

pub async fn register_submit(state: AppState, req: Request) -> Response {
    let form = req.form();
    if !state.config.allow_registration
        || !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token"))
    {
        return forbidden();
    }
    if !registration_open(&state) {
        let lang = i18n::negotiate(req.headers.get("accept-language"));
        let csrf = futsunushi::csrf_token(&req.headers);
        return register_closed_page(&lang, &csrf);
    }
    let login = field(&form, "login").trim().to_string();
    let password = field(&form, "password");
    let display_name = field(&form, "display_name");
    let lang = i18n::negotiate(req.headers.get("accept-language"));
    let csrf = futsunushi::csrf_token(&req.headers);
    let err = |errors: Vec<FormError>| {
        let body = register_form(&lang, &csrf, &login, &display_name, &errors);
        let title = i18n::t(&lang, "register.title");
        page_in(&lang, &title, None, &csrf, &body)
    };
    let mut errors: Vec<FormError> = Vec::new();
    if !futsunushi::valid_slug(&login) || futsunushi::RESERVED_KEYS.contains(&login.as_str()) {
        errors.push(FormError::field(
            "login",
            i18n::t(&lang, "register.error.format"),
        ));
    }
    if password.len() < 8 {
        errors.push(FormError::field(
            "password",
            i18n::t(&lang, "register.error.password_short"),
        ));
    }
    if !errors.is_empty() {
        return err(errors);
    }
    let hash = match futsunushi::hash_password(&password) {
        Ok(h) => h,
        Err(_) => {
            return err(vec![FormError::global(i18n::t(
                &lang,
                "register.error.hash",
            ))])
        }
    };
    let display = if display_name.trim().is_empty() {
        login.clone()
    } else {
        display_name.trim().to_string()
    };
    let created = {
        let conn = state.db.lock().unwrap();
        if db::user_by_login(&conn, &login).ok().flatten().is_some() {
            return err(vec![FormError::field(
                "login",
                i18n::t(&lang, "register.error.taken"),
            )]);
        }
        db::create_user(&conn, &login, &display, &hash, false)
    };
    match created {
        Ok(_) => redirect("/login"),
        Err(_) => err(vec![FormError::global(i18n::t(
            &lang,
            "register.error.failed",
        ))]),
    }
}

pub async fn logout_submit(state: AppState, req: Request) -> Response {
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    if let Some(raw) = futsunushi::cookie_value(&req.headers, futsunushi::SESSION_COOKIE) {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_session(&conn, &futsunushi::sha256_hex(&raw));
    }
    let secure = futsunushi::request_is_https(&state, &req);
    Response::redirect("/login")
        .append_header("set-cookie", &futsunushi::clear_session_cookie_header(secure))
}

// ---------- dashboard / projects ----------

/// Remove code regions from markdown-ish text so @mention
/// scanning does not fire on code samples: fenced blocks
/// (``` … ```), indented blocks (4 spaces / a tab — the Markdown
/// code-block rule) and inline spans (`…`, including multi-backtick
/// spans) are blanked out. An unclosed fence blanks the rest of the
/// text, matching how the renderer would show it.
pub(crate) fn strip_code_regions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out.push('\n');
            continue;
        }
        if in_fence || line.starts_with("    ") || line.starts_with('\t') {
            out.push('\n');
            continue;
        }
        // Inline spans on this line.
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] != '`' {
                out.push(chars[i]);
                i += 1;
                continue;
            }
            let mut j = i;
            while j < chars.len() && chars[j] == '`' {
                j += 1;
            }
            let run = j - i;
            // Find a closing run of the same length.
            let mut k = j;
            let mut close_end: Option<usize> = None;
            while k < chars.len() {
                if chars[k] == '`' {
                    let mut m = k;
                    while m < chars.len() && chars[m] == '`' {
                        m += 1;
                    }
                    if m - k == run {
                        close_end = Some(m);
                        break;
                    }
                    k = m;
                } else {
                    k += 1;
                }
            }
            match close_end {
                Some(end) => {
                    out.push(' ');
                    i = end;
                }
                None => {
                    // Unclosed: the backticks are literal text.
                    for _ in 0..run {
                        out.push('`');
                    }
                    i = j;
                }
            }
        }
    }
    out
}

/// The "AI" badge shown next to an AI worker account's name
/// wherever a user record is the actor (PRs, comments,
/// assignees, members). Language-neutral text; styling is the
/// `.badge.ai` rule in the shared stylesheet (themes may restyle).
pub(crate) const AI_BADGE: &str = "<span class=\"badge ai\">AI</span>";

/// True when `text` mentions `@login` as a standalone token: the
/// character before the `@` must not be a login character or `@`
/// (so email addresses do not count), and the character after the
/// login must not extend it into a different login. Mentions inside
/// code regions do not count.
pub(crate) fn text_mentions_login(text: &str, login: &str) -> bool {
    let text = &strip_code_regions(text);
    let is_login_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let needle = format!("@{login}");
    let mut start = 0usize;
    while let Some(pos) = text[start..].find(&needle) {
        let at = start + pos;
        let before_ok = text[..at]
            .chars()
            .last()
            .map(|c| !is_login_char(c) && c != '@')
            .unwrap_or(true);
        let after_ok = text[at + needle.len()..]
            .chars()
            .next()
            .map(|c| !is_login_char(c))
            .unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
        start = at + needle.len();
    }
    false
}

/// One dashboard to-do row: something waiting for the
/// current user, with the reason it is theirs. `stamp` is the
/// item's own timestamp; a dismissal hides the item until its stamp
/// moves past the dismissed one.
struct TodoItem {
    kind: &'static str,
    ref_id: i64,
    stamp: i64,
    reason_key: &'static str,
    url: String,
    text: String,
    when: i64,
}

fn collect_todos(conn: &db::Connection, user: &User) -> Vec<TodoItem> {
    let mut items: Vec<TodoItem> = Vec::new();
    let visible: std::collections::HashSet<i64> =
        db::projects_for_user(conn, user.id, user.is_admin)
            .unwrap_or_default()
            .iter()
            .map(|p| p.id)
            .collect();
    let closed: std::collections::HashSet<i64> = db::list_statuses(conn)
        .unwrap_or_default()
        .iter()
        .filter(|s| s.is_closed)
        .map(|s| s.id)
        .collect();
    let dismissed = |kind: &str, ref_id: i64, stamp: i64| {
        matches!(
            db::todo_dismissed_stamp(conn, user.id, kind, ref_id),
            Ok(Some(s)) if s >= stamp
        )
    };
    // Assigned open issues.
    if let Ok(assigned) = db::issues_assigned_to(conn, user.id) {
        for (key, _name, issue) in assigned {
            if closed.contains(&issue.status_id) {
                continue;
            }
            if dismissed("assigned", issue.id, issue.updated_at) {
                continue;
            }
            items.push(TodoItem {
                kind: "assigned",
                ref_id: issue.id,
                stamp: issue.updated_at,
                reason_key: "todo.reason.assigned",
                url: format!("/{key}/issues/{}", issue.number),
                text: format!("#{} {}", issue.number, issue.subject),
                when: issue.updated_at,
            });
        }
    }
    // Review-requested open PRs.
    items.extend(collect_todos_prs(conn, user, &visible, &dismissed));
    // Mentions in issue comments.
    if let Ok(journals) = db::all_journals(conn) {
        for j in journals {
            if j.user_id == user.id {
                continue;
            }
            let Some(comment) = &j.comment else { continue };
            if !text_mentions_login(comment, &user.login) {
                continue;
            }
            let Ok(Some(issue)) = db::issue_by_id(conn, j.issue_id) else {
                continue;
            };
            if !visible.contains(&issue.project_id) {
                continue;
            }
            let Ok(Some(project)) = db::project_by_id(conn, issue.project_id) else {
                continue;
            };
            if dismissed("mention_issue", j.id, j.created_at) {
                continue;
            }
            items.push(TodoItem {
                kind: "mention_issue",
                ref_id: j.id,
                stamp: j.created_at,
                reason_key: "todo.reason.mention",
                url: format!("/{}/issues/{}", project.key, issue.number),
                text: format!("#{} {}", issue.number, issue.subject),
                when: j.created_at,
            });
        }
    }
    // Mentions in PR comments.
    if let Ok(comments) = db::all_pr_comments(conn) {
        for c in comments {
            if c.user_id == user.id || !text_mentions_login(&c.body, &user.login) {
                continue;
            }
            let Ok(Some(pr)) = db::pr_by_id(conn, c.pr_id) else {
                continue;
            };
            let Ok(Some(repo)) = db::repo_by_id(conn, pr.repository_id) else {
                continue;
            };
            if !visible.contains(&repo.project_id) {
                continue;
            }
            let Ok(Some(project)) = db::project_by_id(conn, repo.project_id) else {
                continue;
            };
            if dismissed("mention_pr", c.id, c.created_at) {
                continue;
            }
            items.push(TodoItem {
                kind: "mention_pr",
                ref_id: c.id,
                stamp: c.created_at,
                reason_key: "todo.reason.mention",
                url: format!("/{}/{}/pulls/{}", project.key, repo.name, pr.number),
                text: format!("#{} {}", pr.number, pr.title),
                when: c.created_at,
            });
        }
    }
    items.sort_by(|a, b| b.when.cmp(&a.when));
    items.truncate(100);
    items
}

fn collect_todos_prs(
    conn: &db::Connection,
    user: &User,
    visible: &std::collections::HashSet<i64>,
    dismissed: &dyn Fn(&str, i64, i64) -> bool,
) -> Vec<TodoItem> {
    let mut items = Vec::new();
    if let Ok(prs) = db::open_prs_review_requested(conn, user.id) {
        for pr in prs {
            let Ok(Some(repo)) = db::repo_by_id(conn, pr.repository_id) else {
                continue;
            };
            if !visible.contains(&repo.project_id) {
                continue;
            }
            let Ok(Some(project)) = db::project_by_id(conn, repo.project_id) else {
                continue;
            };
            if dismissed("review", pr.id, pr.updated_at) {
                continue;
            }
            items.push(TodoItem {
                kind: "review",
                ref_id: pr.id,
                stamp: pr.updated_at,
                reason_key: "todo.reason.review",
                url: format!("/{}/{}/pulls/{}", project.key, repo.name, pr.number),
                text: format!("#{} {}", pr.number, pr.title),
                when: pr.updated_at,
            });
        }
    }
    items
}

/// One row of the dashboard activity feed.
struct ActivityItem {
    when: i64,
    text: String,
    url: String,
}

/// The lightweight activity feed: a chronological merge
/// of what already exists — issue journals, pull requests and CI
/// pipelines — across the projects the user belongs to. No new
/// event recording; if a source has no rows, it simply contributes
/// nothing.
fn collect_activity(
    conn: &db::Connection,
    projects: &[db::Project],
) -> Vec<ActivityItem> {
    use std::collections::HashMap;
    let mut items: Vec<ActivityItem> = Vec::new();
    if projects.is_empty() {
        return items;
    }
    let project_keys: HashMap<i64, String> =
        projects.iter().map(|p| (p.id, p.key.clone())).collect();
    let users: HashMap<i64, String> = db::list_users(conn)
        .unwrap_or_default()
        .into_iter()
        .map(|u| (u.id, u.display_name))
        .collect();
    let actor = |id: i64| users.get(&id).cloned().unwrap_or_default();

    // Issue journals: comments and status/assignment changes.
    let mut issues: HashMap<i64, db::Issue> = HashMap::new();
    for p in projects {
        for i in db::all_issues(conn, p.id).unwrap_or_default() {
            issues.insert(i.id, i);
        }
    }
    for j in db::all_journals(conn).unwrap_or_default() {
        let Some(issue) = issues.get(&j.issue_id) else { continue };
        let key = &project_keys[&issue.project_id];
        let what = if !j.details.is_empty() {
            j.details.clone()
        } else if let Some(c) = &j.comment {
            let first: String = c.chars().take(60).collect();
            format!("コメント: {first}")
        } else {
            continue;
        };
        items.push(ActivityItem {
            when: j.created_at,
            text: format!(
                "{} #{} {} — {}",
                actor(j.user_id),
                issue.number,
                issue.subject,
                what
            ),
            url: format!("/{}/issues/{}", key, issue.number),
        });
    }
    // Pull requests: creation and merge.
    let mut all_repos: Vec<db::Repository> = Vec::new();
    for p in projects {
        all_repos.extend(db::repos_for_project(conn, p.id).unwrap_or_default());
    }
    for repo in &all_repos {
        let key = &project_keys[&repo.project_id];
        for pr in db::list_pull_requests(conn, repo.id, None).unwrap_or_default() {
            let url = format!("/{}/{}/pulls/{}", key, repo.name, pr.number);
            items.push(ActivityItem {
                when: pr.created_at,
                text: format!(
                    "{} PR #{} {} を作成",
                    actor(pr.author_id),
                    pr.number,
                    pr.title
                ),
                url: url.clone(),
            });
            if pr.status == "merged" {
                if let (Some(merged_at), Some(merger)) = (pr.merged_at, pr.merged_by) {
                    items.push(ActivityItem {
                        when: merged_at,
                        text: format!(
                            "{} PR #{} {} をマージ",
                            actor(merger),
                            pr.number,
                            pr.title
                        ),
                        url,
                    });
                }
            }
        }
    }
    // CI pipelines that finished.
    for repo in &all_repos {
        for p in db::list_ci_pipelines(conn, repo.id, 200).unwrap_or_default() {
            if p.finished_at == 0 {
                continue;
            }
            let finished = p.finished_at;
            let key = &project_keys[&p.project_id];
            items.push(ActivityItem {
                when: finished,
                text: format!(
                    "{} CIパイプライン #{}（{}）が {} で終了",
                    actor(p.actor_id),
                    p.number,
                    p.ref_name,
                    p.status
                ),
                url: format!("/{}/ci/{}", key, p.id),
            });
        }
    }
    items.sort_by(|a, b| b.when.cmp(&a.when));
    items.truncate(30);
    items
}

pub async fn dashboard(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let projects = {
        let conn = state.db.lock().unwrap();
        db::projects_for_user(&conn, user.id, user.is_admin).unwrap_or_default()
    };
    let mut rows = String::new();
    for p in &projects {
        rows.push_str(&format!(
            "<tr><td><a href=\"/{}\">{}</a></td><td>{}</td><td class=\"desc-cell\">{}</td></tr>",
            esc(&p.key),
            esc(&p.key),
            esc(&p.name),
            esc(&p.description)
        ));
    }
    let lang = &user.locale;
    // To-Do aggregation: assigned issues, review
    // requests and @mentions, each with its reason and a dismiss
    // (done) button. In-site only — no mail is sent.
    let todos = {
        let conn = state.db.lock().unwrap();
        collect_todos(&conn, &user)
    };
    let todo_html = if todos.is_empty() {
        format!(
            "<h2>{}</h2><p>{}</p>",
            i18n::t(lang, "todo.title"),
            i18n::t(lang, "todo.empty")
        )
    } else {
        let mut rows = String::new();
        for item in &todos {
            rows.push_str(&format!(
                "<tr><td><span class=\"badge\">{}</span></td>\
                 <td><a href=\"{}\">{}</a></td><td>{}</td>\
                 <td><form method=\"post\" action=\"/todos/dismiss\" class=\"inline-form\">{}\
                 <input type=\"hidden\" name=\"kind\" value=\"{}\">\
                 <input type=\"hidden\" name=\"ref_id\" value=\"{}\">\
                 <input type=\"hidden\" name=\"stamp\" value=\"{}\">\
                 <button type=\"submit\">{}</button></form></td></tr>",
                i18n::t(lang, item.reason_key),
                esc(&item.url),
                esc(&item.text),
                fmt_ts(item.when),
                csrf_field(&csrf),
                item.kind,
                item.ref_id,
                item.stamp,
                i18n::t(lang, "todo.dismiss")
            ));
        }
        format!(
            "<h2>{} ({})</h2><div class=\"tbl-wrap\"><table class=\"list\">{}</table></div>",
            i18n::t(lang, "todo.title"),
            todos.len(),
            rows
        )
    };
    // With no projects yet, an empty headed table reads as broken;
    // show the blankslate with the same "new project" lead-in
    // instead (Primer blankslate, existing copy only).
    let listing = if projects.is_empty() {
        format!(
            "<div class=\"blankslate\"><p><a href=\"/projects/new\">{}</a></p></div>",
            i18n::t(lang, "dashboard.new")
        )
    } else {
        format!(
            "<p><a href=\"/projects/new\">{}</a></p>\
             <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
            i18n::t(lang, "dashboard.new"),
            i18n::t(lang, "dashboard.col.key"),
            i18n::t(lang, "dashboard.col.name"),
            i18n::t(lang, "dashboard.col.description"),
            rows
        )
    };
    // Activity feed: the merged recent events of the
    // user's projects, below the to-dos and the project list.
    let activity = {
        let conn = state.db.lock().unwrap();
        collect_activity(&conn, &projects)
    };
    let activity_html = if activity.is_empty() {
        format!(
            "<h2>{}</h2><p>{}</p>",
            i18n::t(lang, "dashboard.activity"),
            i18n::t(lang, "dashboard.activity.empty")
        )
    } else {
        let mut rows = String::new();
        for item in &activity {
            rows.push_str(&format!(
                "<tr><td>{}</td><td><a href=\"{}\">{}</a></td></tr>",
                fmt_ts(item.when),
                esc(&item.url),
                esc(&item.text)
            ));
        }
        format!(
            "<h2>{}</h2><div class=\"tbl-wrap\"><table class=\"list\">{}</table></div>",
            i18n::t(lang, "dashboard.activity"),
            rows
        )
    };
    let body = format!(
        "<h1>{}</h1>{}{}{}",
        i18n::t(lang, "dashboard.title"),
        todo_html,
        listing,
        activity_html
    );
    let title = i18n::t(lang, "dashboard.title");
    page(&title, Some(&user), &csrf, &body)
}

/// Dismiss one dashboard to-do. The stamp comes from the
/// rendered form; the item reappears when its stamp moves past it.
pub async fn todo_dismiss_submit(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let kind = field(&form, "kind");
    if !["assigned", "review", "mention_issue", "mention_pr"].contains(&kind.as_str()) {
        return forbidden();
    }
    let ref_id: i64 = field(&form, "ref_id").parse().unwrap_or(0);
    let stamp: i64 = field(&form, "stamp").parse().unwrap_or(0);
    if ref_id <= 0 {
        return forbidden();
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::dismiss_todo(&conn, user.id, &kind, ref_id, stamp);
    }
    redirect("/")
}

/// The project create form, shared by the fresh page and the
/// validation failure re-render (submitted values kept).
fn project_form(
    user: &User,
    csrf: &str,
    key_value: &str,
    name_value: &str,
    description_value: &str,
    errors: &[FormError],
) -> String {
    let lang = &user.locale;
    let crumbs = root_crumbs(
        lang,
        vec![(
            i18n::t(lang, "project_new.title"),
            "/projects/new".to_string(),
        )],
    );
    format!(
        "{}<h1>{}</h1>{}<form method=\"post\" action=\"/projects\" class=\"vform\">{}\
         <p><label>{}<br><input id=\"field-key\" name=\"key\" required value=\"{}\"></label>{}</p>\
         <p><label>{}<br><input name=\"name\" required value=\"{}\"></label></p>\
         <p><label>{} <span class=\"opt\">{}</span><br><textarea name=\"description\" rows=\"3\" cols=\"50\">{}</textarea></label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        crumbs,
        i18n::t(lang, "project_new.title"),
        error_summary(lang, errors),
        csrf_field(csrf),
        i18n::t(lang, "project_new.key_hint"),
        esc(key_value),
        field_error(errors, "key"),
        i18n::t(lang, "project_new.name"),
        esc(name_value),
        i18n::t(lang, "project_new.description"),
        i18n::t(lang, "common.optional"),
        esc(description_value),
        i18n::t(lang, "common.create")
    )
}

pub async fn new_project_page(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let body = project_form(&user, &csrf, "", "", "", &[]);
    let title = i18n::t(&user.locale, "project_new.title");
    page(&title, Some(&user), &csrf, &body)
}

pub async fn create_project(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let key = field(&form, "key").trim().to_string();
    let name = field(&form, "name");
    let description = field(&form, "description");
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = user.locale.clone();
    let err = |errors: Vec<FormError>| {
        let body = project_form(&user, &csrf, &key, &name, &description, &errors);
        let title = i18n::t(&lang, "project_new.title");
        page(&title, Some(&user), &csrf, &body)
    };
    if !futsunushi::valid_slug(&key) || futsunushi::RESERVED_KEYS.contains(&key.as_str()) {
        return err(vec![FormError::field(
            "key",
            i18n::t(&lang, "project_new.error.key"),
        )]);
    }
    let created = {
        let conn = state.db.lock().unwrap();
        if db::project_by_key(&conn, &key).ok().flatten().is_some() {
            return err(vec![FormError::field(
                "key",
                i18n::t(&lang, "project_new.error.taken"),
            )]);
        }
        db::create_project(&conn, &key, name.trim(), description.trim(), user.id)
    };
    match created {
        Ok(_) => redirect(&format!("/{key}")),
        Err(_) => err(vec![FormError::global(i18n::t(
            &lang,
            "project_new.error.failed",
        ))]),
    }
}

// ---------- project detail / members / repositories ----------

pub(crate) fn load_project_for(
    state: &AppState,
    user: &User,
    key: &str,
) -> Option<(Project, String)> {
    let conn = state.db.lock().ok()?;
    let project = db::project_by_key(&conn, key).ok()??;
    let role = match db::member_role(&conn, project.id, user).ok()? {
        Some(r) => r,
        None => {
            // Existence hiding: the page
            // answers the same 404 as a missing project, but the
            // server log records the real reason in structured
            // form for the operator.
            crate::access_log::log_not_member("web", user, &project);
            return None;
        }
    };
    Some((project, role))
}

pub async fn project_page(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &user.locale;
    // Everything the page shows is gathered under one lock: the
    // repositories and members, the issue counts, and the
    // per-repository open PR
    // counts, the wiki page count, the total spent hours and the
    // five most recently updated issues.
    let (repos, members, counts, statuses, open_pr_by_repo, wiki_count, total_hours, recent_issues) = {
        let conn = state.db.lock().unwrap();
        let repos = db::repos_for_project(&conn, project.id).unwrap_or_default();
        let mut open_pr_by_repo: std::collections::HashMap<i64, i64> =
            std::collections::HashMap::new();
        for r in &repos {
            let n = db::list_pull_requests(&conn, r.id, Some("open"))
                .map(|v| v.len() as i64)
                .unwrap_or(0);
            open_pr_by_repo.insert(r.id, n);
        }
        let wiki_count = db::list_wiki_pages(&conn, project.id)
            .map(|v| v.len() as i64)
            .unwrap_or(0);
        let total_hours: f64 = db::spent_by_issue(&conn, project.id)
            .map(|rows| rows.iter().map(|(_, h)| *h).sum())
            .unwrap_or(0.0);
        let mut recent = db::all_issues(&conn, project.id).unwrap_or_default();
        recent.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.number.cmp(&a.number))
        });
        recent.truncate(5);
        (
            repos,
            db::list_members(&conn, project.id).unwrap_or_default(),
            db::issue_counts(&conn, project.id).unwrap_or((0, 0)),
            db::list_statuses(&conn).unwrap_or_default(),
            open_pr_by_repo,
            wiki_count,
            total_hours,
            recent,
        )
    };
    let open_pr_total: i64 = open_pr_by_repo.values().sum();

    // A-1: stats strip — the project's headline numbers in one row,
    // each linking to the list it summarizes.
    let stats = format!(
        "<div class=\"stats\">\
         <a class=\"stat\" href=\"/{k}/issues\"><span class=\"stat-num\">{open}</span>\
         <span class=\"stat-label\">{open_label}</span></a>\
         <a class=\"stat\" href=\"#repos\"><span class=\"stat-num\">{prs}</span>\
         <span class=\"stat-label\">{prs_label}</span></a>\
         <a class=\"stat\" href=\"#repos\"><span class=\"stat-num\">{repo_count}</span>\
         <span class=\"stat-label\">{repos_label}</span></a>\
         <a class=\"stat\" href=\"#members\"><span class=\"stat-num\">{member_count}</span>\
         <span class=\"stat-label\">{members_label}</span></a>\
         <a class=\"stat\" href=\"/{k}/wiki\"><span class=\"stat-num\">{wiki_count}</span>\
         <span class=\"stat-label\">{wiki_label}</span></a>\
         <a class=\"stat\" href=\"/{k}/time_entries\"><span class=\"stat-num\">{hours}</span>\
         <span class=\"stat-label\">{hours_label}</span></a></div>",
        k = esc(&key),
        open = counts.1,
        open_label = i18n::t(lang, "project.stats.open_issues"),
        prs = open_pr_total,
        prs_label = i18n::t(lang, "project.stats.open_prs"),
        repo_count = repos.len(),
        repos_label = i18n::t(lang, "project.repos"),
        member_count = members.len(),
        members_label = i18n::t(lang, "project.members"),
        wiki_count = wiki_count,
        wiki_label = i18n::t(lang, "project.stats.wiki_pages"),
        hours = crate::issues_web::fmt_hours(total_hours),
        hours_label = i18n::t(lang, "project.stats.total_hours"),
    );

    // A-2: repository rows with freshness (last commit, branch
    // count, open PR count). Partial degradation: a repository whose
    // git data cannot be read degrades only its own git-derived
    // cells ("—", or "no commits yet" when the default branch has
    // no commit yet); the project page itself must still render.
    let mut repo_rows = String::new();
    for r in &repos {
        let disk = state.config.repos_dir.join(&r.disk_path);
        let (last_commit_cell, branch_cell) = if disk.is_dir() {
            let branch_count = git_ops::list_branches(&disk).len();
            let cell = if !git_ops::ref_exists(&disk, &r.default_branch) {
                esc(&i18n::t(lang, "project.no_commits"))
            } else {
                match git_ops::list_commits(&disk, &r.default_branch, 1) {
                    Ok(commits) if !commits.is_empty() => {
                        let c = &commits[0];
                        let short: String = c.sha.chars().take(8).collect();
                        format!(
                            "<a href=\"/{}/{}/commit/{}\"><code>{}</code></a> {} <small>{}</small>",
                            esc(&key),
                            esc(&r.name),
                            esc(&c.sha),
                            esc(&short),
                            esc(&c.subject),
                            esc(&fmt_ts(c.timestamp))
                        )
                    }
                    _ => "—".to_string(),
                }
            };
            (cell, branch_count.to_string())
        } else {
            ("—".to_string(), "—".to_string())
        };
        let pr_count = open_pr_by_repo.get(&r.id).copied().unwrap_or(0);
        repo_rows.push_str(&format!(
            "<tr><td><a href=\"/{}/{}\">{}</a></td><td>{}</td><td>{}</td>\
             <td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            esc(&key),
            esc(&r.name),
            esc(&r.name),
            esc(&r.default_branch),
            last_commit_cell,
            branch_cell,
            pr_count
        ));
    }

    // A-10: with no repositories the section is a blankslate, not a
    // heading over an empty table; admins get a lead-in to the
    // create form on the project settings page.
    let repos_section = if repos.is_empty() {
        let lead = if role == "admin" {
            format!(
                " <a href=\"/{}/settings#repo-create\">{}</a>",
                esc(&key),
                i18n::t(lang, "project.repo_create")
            )
        } else {
            String::new()
        };
        format!(
            "<h2 id=\"repos\">{}</h2><div class=\"blankslate\"><p>{}{}</p></div>",
            i18n::t(lang, "project.repos"),
            i18n::t(lang, "project.no_repos"),
            lead
        )
    } else {
        format!(
            "<h2 id=\"repos\">{}</h2><table><tr><th>{}</th><th>{}</th><th>{}</th>\
             <th class=\"num\">{}</th><th class=\"num\">{}</th></tr>{}</table>",
            i18n::t(lang, "project.repos"),
            i18n::t(lang, "dashboard.col.name"),
            i18n::t(lang, "project.col.default_branch"),
            i18n::t(lang, "project.col.last_commit"),
            i18n::t(lang, "repo.branches"),
            i18n::t(lang, "project.stats.open_prs"),
            repo_rows
        )
    };
    // A-3: the five most recently updated issues, with the same
    // status badges as the issue list.
    let status_badge = |status_id: i64| {
        statuses
            .iter()
            .find(|s| s.id == status_id)
            .map(|s| {
                format!(
                    "<span class=\"badge {}\">{}</span>",
                    if s.is_closed { "st-closed" } else { "st-open" },
                    esc(&s.name)
                )
            })
            .unwrap_or_default()
    };
    let mut recent_rows = String::new();
    for issue in &recent_issues {
        recent_rows.push_str(&format!(
            "<tr><td><a href=\"/{k}/issues/{n}\">#{n}</a></td>\
             <td><a href=\"/{k}/issues/{n}\">{subject}</a></td>\
             <td>{status}</td><td>{updated}</td></tr>",
            k = esc(&key),
            n = issue.number,
            subject = esc(&issue.subject),
            status = status_badge(issue.status_id),
            updated = esc(&fmt_ts(issue.updated_at)),
        ));
    }
    let recent_section = if recent_issues.is_empty() {
        format!(
            "<h2>{}</h2><div class=\"blankslate\"><p>{}</p></div>",
            i18n::t(lang, "project.recent_issues"),
            i18n::t(lang, "project.no_recent_issues")
        )
    } else {
        format!(
            "<h2>{}</h2><table><tr><th>#</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table>",
            i18n::t(lang, "project.recent_issues"),
            i18n::t(lang, "common.subject"),
            i18n::t(lang, "common.status"),
            i18n::t(lang, "issue.meta.updated"),
            recent_rows
        )
    };

    // AI worker accounts in the member list carry the AI badge,
    // so it is visible at a glance who is not human.
    let ai_logins: std::collections::HashSet<String> = {
        let conn = state.db.lock().unwrap();
        members
            .iter()
            .filter_map(|(login, _, _)| {
                db::user_by_login(&conn, login)
                    .ok()
                    .flatten()
                    .filter(|u| u.is_ai)
                    .map(|_| login.clone())
            })
            .collect()
    };
    let mut member_rows = String::new();
    for (login, display, mrole) in &members {
        let badge = if ai_logins.contains(login) {
            format!(" {}", AI_BADGE)
        } else {
            String::new()
        };
        member_rows.push_str(&format!(
            "<tr><td>{}{}</td><td>{}</td><td>{}</td></tr>",
            esc(display),
            badge,
            esc(login),
            esc(mrole)
        ));
    }
    let members_section = format!(
        "<h2 id=\"members\">{}</h2><table><tr><th>{}</th><th>{}</th><th>{}</th></tr>{}</table>",
        i18n::t(lang, "project.members"),
        i18n::t(lang, "project.col.display_name"),
        i18n::t(lang, "project.col.login"),
        i18n::t(lang, "project.col.role"),
        member_rows
    );
    // The project overview shows status and recent activity.
    // The old middot-separated link row is replaced by the shared
    // project tab bar, and the admin forms (repository creation,
    // member addition, AI and plugin settings) moved to the
    // project settings page (project_settings_page below).
    let repos_href = match repos.first() {
        Some(r) => format!("/{}/{}", key, r.name),
        None => format!("/{key}#repos"),
    };
    let sidebar = project_sidebar_html(
        lang,
        &project,
        &role,
        "overview",
        counts.1,
        open_pr_total,
        &repos_href,
    );
    let crumbs = project_crumbs(lang, &project, vec![]);
    let body = format!(
        "{crumbs}<h1>{}（{}）</h1><p>{}</p>{stats}\
         <form method=\"get\" action=\"/{}/search\"><p>\
         <input name=\"q\" placeholder=\"{}\" size=\"30\" aria-label=\"{}\"> \
         <button type=\"submit\">{}</button></p></form>\
         {repos_section}{recent_section}{members_section}",
        esc(&project.name),
        esc(&project.key),
        esc(&project.description),
        esc(&project.key),
        i18n::t(lang, "project.search.placeholder"),
        i18n::t(lang, "common.search"),
        i18n::t(lang, "common.search"),
        crumbs = crumbs,
        stats = stats,
        repos_section = repos_section,
        recent_section = recent_section,
        members_section = members_section
    );
    page_project(&project.name.clone(), Some(&user), &csrf, &body, sidebar)
}

/// Project settings: the admin forms
/// that used to crowd the project overview — repository creation,
/// member addition, the AI permission toggles and the plugin
/// settings — live here, one section per concern, with the
/// workflow administration linked as a fellow settings page.
/// Project admins only: non-admins get 403 and never see the
/// Settings tab. The forms themselves (actions, fields, CSRF) are
/// unchanged from the overview era; only their home moved, and
/// their POST handlers now redirect back here.
pub async fn project_settings_page(state: AppState, req: Request) -> Response {
    project_settings_page_inner(&state, &req, None, 200)
}

/// Form states carried into a validation-failure re-render of the
/// settings page: issue templates, transition rules, and webhooks.
/// The state includes the submitted values and validation errors.
#[derive(Default)]
pub(crate) struct SettingsForms {
    pub tpl: Option<crate::templates_web::TplState>,
    pub rule: Option<crate::automation_web::RuleFormState>,
    pub hook: Option<crate::kotoshironushi_hooks_web::HookFormState>,
}

/// The settings page body, shared with the template-save failure
/// re-render: a failed project-template save comes back
/// here with the submitted values restored.
pub(crate) fn project_settings_page_inner(
    state: &AppState,
    req: &Request,
    forms: Option<SettingsForms>,
    status_code: u16,
) -> Response {
    let SettingsForms { tpl, rule, hook } = forms.unwrap_or_default();
    let tpl = tpl.unwrap_or_default();
    let rule = rule.unwrap_or_default();
    let hook = hook.unwrap_or_default();
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    if role != "admin" {
        return forbidden();
    }
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &user.locale;
    let crumbs = project_crumbs(
        lang,
        &project,
        vec![(
            i18n::t(lang, "nav.settings"),
            format!("/{}/settings", project.key),
        )],
    );
    let sidebar = project_sidebar(&state, lang, &project, &role, "settings");
    let checked = |on: bool| if on { " checked" } else { "" };
    let plugins_section = crate::sarutahiko::settings_section(&state, &project, lang, &csrf);
    // Project-scope issue templates: the project's own
    // templates shadow the global ones at issue-creation time.
    let templates_section = {
        let conn = state.db.lock().unwrap();
        let templates =
            db::issue_templates_in_scope(&conn, Some(project.id)).unwrap_or_default();
        let trackers = db::list_trackers(&conn).unwrap_or_default();
        let people: Vec<(i64, String)> = db::members_with_ids(&conn, project.id)
            .unwrap_or_default()
            .iter()
            .map(|(uid, login, display, _)| {
                (*uid, user_label_text(display, login))
            })
            .collect();
        crate::templates_web::section(
            lang,
            &csrf,
            &format!("/{}/settings/templates", project.key),
            Some(&i18n::t(lang, "template.project_note")),
            &templates,
            &trackers,
            &people,
            &tpl,
        )
    };
    // PR template: one body template per project, the
    // same DB-registration approach as the issue templates.
    let pr_template_section = {
        let conn = state.db.lock().unwrap();
        let current = db::pr_template_body(&conn, project.id)
            .ok()
            .flatten()
            .unwrap_or_default();
        format!(
            "<h2>{}</h2><p>{}</p>\
             <form method=\"post\" action=\"/{}/settings/pr_template\">{}\
             <p><textarea name=\"body\" rows=\"6\" cols=\"70\">{}</textarea></p>\
             <p><button type=\"submit\">{}</button></p></form>",
            i18n::t(lang, "pulls.template.title"),
            i18n::t(lang, "pulls.template.note"),
            esc(&key),
            csrf_field(&csrf),
            esc(&current),
            i18n::t(lang, "common.save")
        )
    };
    // Merge approval rules: one small form per
    // repository on this same settings page (no settings sprawl).
    let merge_rules_section = {
        let conn = state.db.lock().unwrap();
        let repos = db::repos_for_project(&conn, project.id).unwrap_or_default();
        if repos.is_empty() {
            String::new()
        } else {
            let mut forms = String::new();
            for r in &repos {
                let required = db::merge_rule_required(&conn, r.id).unwrap_or(0);
                forms.push_str(&format!(
                    "<form method=\"post\" action=\"/{}/settings/merge_rules\">{}\
                     <p><code>{}</code> <label>{} \
                     <input type=\"number\" name=\"required_approvals\" min=\"0\" max=\"99\" value=\"{}\"></label> \
                     <input type=\"hidden\" name=\"repository_id\" value=\"{}\">\
                     <button type=\"submit\">{}</button></p></form>",
                    esc(&key),
                    csrf_field(&csrf),
                    esc(&r.name),
                    i18n::t(lang, "pulls.merge_rules.required"),
                    required,
                    r.id,
                    i18n::t(lang, "common.save")
                ));
            }
            format!(
                "<h2>{}</h2><p>{}</p>{}",
                i18n::t(lang, "pulls.merge_rules.title"),
                i18n::t(lang, "pulls.merge_rules.note"),
                forms
            )
        }
    };
    // Default branch: one small form per repository, on this same
    // settings page next to the merge rules (DESIGN.md 5.46). The
    // choices come from the on-disk repository, so a branch that
    // does not exist can never be submitted.
    let default_branch_section = {
        let conn = state.db.lock().unwrap();
        let repos = db::repos_for_project(&conn, project.id).unwrap_or_default();
        if repos.is_empty() {
            String::new()
        } else {
            let mut forms = String::new();
            for r in &repos {
                let disk = state.config.repos_dir.join(&r.disk_path);
                let branches = git_ops::list_branches(&disk);
                if branches.is_empty() {
                    forms.push_str(&format!(
                        "<p><code>{}</code> {}</p>",
                        esc(&r.name),
                        i18n::t(lang, "repos.default_branch.none")
                    ));
                    continue;
                }
                let mut options = String::new();
                for b in &branches {
                    let selected = if *b == r.default_branch { " selected" } else { "" };
                    options.push_str(&format!(
                        "<option value=\"{}\"{}>{}</option>",
                        esc(b),
                        selected,
                        esc(b)
                    ));
                }
                forms.push_str(&format!(
                    "<form method=\"post\" action=\"/{}/settings/default_branch\">{}
                     <p><code>{}</code> <label>{}
                     <select name=\"branch\">{}</select></label>
                     <input type=\"hidden\" name=\"repository_id\" value=\"{}\">
                     <button type=\"submit\">{}</button></p></form>",
                    esc(&key),
                    csrf_field(&csrf),
                    esc(&r.name),
                    i18n::t(lang, "repos.default_branch.label"),
                    options,
                    r.id,
                    i18n::t(lang, "common.save")
                ));
            }
            format!(
                "<h2>{}</h2><p>{}</p>{}",
                i18n::t(lang, "repos.default_branch.title"),
                i18n::t(lang, "repos.default_branch.note"),
                forms
            )
        }
    };
    // CI/CD: project variables and the per-repository
    // CI-required flag, next to the merge rules they interact with.
    let ci_sections = crate::hayatama_web::settings_sections(state, &project, lang, &csrf);
    // Automation: transition rules + the CI-failure
    // auto-issue toggle, and the webhook subscriptions.
    let automation_section =
        crate::automation_web::section(state, &project, lang, &csrf, &rule);
    let webhooks_section =
        crate::kotoshironushi_hooks_web::section(state, &project, lang, &csrf, &hook);
    // Member addition: the candidates are the registered users
    // who are not members yet, chosen from a select so a login
    // never has to be looked up on the user administration page
    // first (DESIGN.md 5.41). The POST contract is unchanged:
    // the select posts the chosen account's login as `login`.
    let member_add_section = {
        let conn = state.db.lock().unwrap();
        let member_ids: std::collections::HashSet<i64> =
            db::members_with_ids(&conn, project.id)
                .unwrap_or_default()
                .iter()
                .map(|(uid, _, _, _)| *uid)
                .collect();
        let candidates: Vec<_> = db::list_users(&conn)
            .unwrap_or_default()
            .into_iter()
            .filter(|u| !member_ids.contains(&u.id))
            .collect();
        if candidates.is_empty() {
            format!(
                "<h2>{}</h2><p>{}</p>",
                i18n::t(lang, "project.member_add"),
                i18n::t(lang, "project.member_none")
            )
        } else {
            let mut options = String::new();
            for u in &candidates {
                options.push_str(&format!(
                    "<option value=\"{}\">{}</option>",
                    esc(&u.login),
                    esc(&user_label_text(&u.display_name, &u.login))
                ));
            }
            format!(
                "<h2>{}</h2><form method=\"post\" action=\"/{}/members\">{}\
                 <p><label>{}<br><select name=\"login\" required>{}</select></label> \
                 <label>{} <select name=\"role\"><option value=\"developer\">developer</option>\
                 <option value=\"viewer\">viewer</option><option value=\"admin\">admin</option></select></label> \
                 <button type=\"submit\">{}</button></p></form>",
                i18n::t(lang, "project.member_add"),
                esc(&key),
                csrf_field(&csrf),
                i18n::t(lang, "project.login_id"),
                options,
                i18n::t(lang, "project.col.role"),
                i18n::t(lang, "common.add")
            )
        }
    };
    // Current members, each with a remove form (DESIGN.md 5.46).
    // The last remaining admin cannot be removed; the handler
    // enforces that, so the button is rendered for everyone.
    let member_list_section = {
        let conn = state.db.lock().unwrap();
        let members = db::members_with_ids(&conn, project.id).unwrap_or_default();
        if members.is_empty() {
            String::new()
        } else {
            let mut rows = String::new();
            for (uid, login, display, mrole) in &members {
                rows.push_str(&format!(
                    "<tr><td>{}</td><td>{}</td><td>{}</td><td>\
                     <form method=\"post\" action=\"/{}/members/delete\">{}\
                     <input type=\"hidden\" name=\"user_id\" value=\"{}\">\
                     <button type=\"submit\">{}</button></form></td></tr>",
                    esc(&user_label_text(display, login)),
                    esc(login),
                    esc(mrole),
                    esc(&key),
                    csrf_field(&csrf),
                    uid,
                    i18n::t(lang, "project.member_remove")
                ));
            }
            format!(
                "<h2>{}</h2><table><tr><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{}</table>",
                i18n::t(lang, "project.members"),
                i18n::t(lang, "project.col.display_name"),
                i18n::t(lang, "project.col.login"),
                i18n::t(lang, "project.col.role"),
                rows
            )
        }
    };
    // Layout (DESIGN.md 5.42, GitHub/GitLab settings pattern):
    // a section navigation on the left and the settings grouped
    // into cards on the right. This is a re-arrangement of the
    // same sections — every form, field name and POST target is
    // unchanged. There is no project-level destructive operation
    // in the product, so there is no danger-zone card; per-item
    // delete buttons stay inside their own sections.
    let body = format!(
        "{crumbs}<h1>{}</h1>\
         <div class=\"settings-layout\">\
         <nav class=\"settings-nav\" aria-label=\"{nav_label}\">\
         <a href=\"#sec-general\">{nav_general}</a>\
         <a href=\"#sec-repos\">{nav_repos}</a>\
         <a href=\"#sec-members\">{nav_members}</a>\
         <a href=\"#sec-templates\">{nav_templates}</a>\
         <a href=\"#sec-ci\">{nav_ci}</a>\
         <a href=\"#sec-integrations\">{nav_integrations}</a>\
         </nav>\
         <div class=\"settings-main\">\
         <section class=\"settings-card\" id=\"sec-general\">\
         <h2>{}</h2><form method=\"post\" action=\"/{}/ai_settings\">{}\
         <p><label><input type=\"checkbox\" name=\"ai_merge_allowed\"{}> {}</label><br>\
         <label><input type=\"checkbox\" name=\"ai_direct_push_allowed\"{}> {}</label></p>\
         <p><button type=\"submit\">{}</button></p></form>\
         <h2>{}</h2><p>{} <a href=\"/{}/workflow\">{}</a></p>\
         </section>\
         <section class=\"settings-card\" id=\"sec-repos\">\
         <h2 id=\"repo-create\">{}</h2><form method=\"post\" action=\"/{}/repos\">{}\
         <p><label>{}<br><input name=\"name\" required></label> \
         <button type=\"submit\">{}</button></p></form>\
         {merge_rules_section}\
         {default_branch_section}\
         {pr_template_section}\
         </section>\
         <section class=\"settings-card\" id=\"sec-members\">{member_add_section}{member_list_section}</section>\
         <section class=\"settings-card\" id=\"sec-templates\">{templates_section}</section>\
         <section class=\"settings-card\" id=\"sec-ci\">{ci_sections}</section>\
         <section class=\"settings-card\" id=\"sec-integrations\">\
         {automation_section}\
         {webhooks_section}\
         {plugins_section}\
         </section>\
         </div></div>",
        i18n::t(lang, "nav.settings"),
        i18n::t(lang, "project.ai_settings"),
        esc(&key),
        csrf_field(&csrf),
        checked(project.ai_merge_allowed),
        i18n::t(lang, "project.ai_merge_allowed"),
        checked(project.ai_direct_push_allowed),
        i18n::t(lang, "project.ai_direct_push_allowed"),
        i18n::t(lang, "common.save"),
        i18n::t(lang, "workflow.title"),
        i18n::t(lang, "project.settings.workflow_note"),
        esc(&key),
        i18n::t(lang, "workflow.title"),
        i18n::t(lang, "project.repo_create"),
        esc(&key),
        csrf_field(&csrf),
        i18n::t(lang, "project.repo_name"),
        i18n::t(lang, "common.create"),
        crumbs = crumbs,
        nav_label = i18n::t(lang, "settings.nav_label"),
        nav_general = i18n::t(lang, "settings.nav.general"),
        nav_repos = i18n::t(lang, "settings.nav.repos"),
        nav_members = i18n::t(lang, "settings.nav.members"),
        nav_templates = i18n::t(lang, "settings.nav.templates"),
        nav_ci = i18n::t(lang, "settings.nav.ci"),
        nav_integrations = i18n::t(lang, "settings.nav.integrations"),
        member_add_section = member_add_section,
        member_list_section = member_list_section,
        plugins_section = plugins_section,
        templates_section = templates_section,
        pr_template_section = pr_template_section,
        merge_rules_section = merge_rules_section,
        default_branch_section = default_branch_section,
        ci_sections = ci_sections,
        automation_section = automation_section,
        webhooks_section = webhooks_section
    );
    let mut resp = page_project(&i18n::t(lang, "nav.settings"), Some(&user), &csrf, &body, sidebar);
    resp.status = status_code;
    resp
}

/// Update one installed plugin's per-project enablement and settings
/// (DESIGN.md 5.8). Project admins only. This never installs
/// anything: the plugin must already exist on the server filesystem
/// (its manifest is the source of truth for the settings schema), and
/// unknown plugin ids are refused. Changes are written to the audit
/// log (plugin_audit).
pub async fn update_plugin_settings(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    if role != "admin" {
        return forbidden();
    }
    let plugin_id = field(&form, "plugin_id");
    let manifests = crate::sarutahiko::load_manifests(&state);
    let Some(manifest) = manifests.iter().find(|m| m.id == plugin_id) else {
        return not_found();
    };
    let enabled = field(&form, "enabled") == "on";
    {
        let conn = state.db.lock().unwrap();
        let was_enabled = db::plugin_enabled(&conn, project.id, &manifest.id).unwrap_or(false);
        // Provider plugins need the site administrator's approval
        // before a project can enable them. The approval check is
        // enforced here when saving the form.
        let enabled = enabled
            && (!manifest.is_provider()
                || crate::sarutahiko::provider_site_allowed(&conn, &manifest.id));
        let _ = db::set_plugin_enabled(&conn, project.id, &manifest.id, enabled);
        if was_enabled != enabled {
            let action = if enabled { "enabled" } else { "disabled" };
            let _ = db::log_plugin_audit(&conn, project.id, &manifest.id, action, user.id, "");
            eprintln!(
                "okuninushi: plugins: '{}' {} for project '{}' by {}",
                manifest.id, action, project.key, user.login
            );
        }
        if enabled && manifest.is_provider() {
            // One provider per capability per project: enabling
            // this one disables any other provider of the same
            // capability (audited inside).
            crate::sarutahiko::enforce_provider_exclusivity(
                &conn,
                &manifests,
                project.id,
                manifest,
                user.id,
            );
        }
        let stored: std::collections::HashMap<String, String> =
            db::plugin_setting_values(&conn, project.id, &manifest.id)
                .unwrap_or_default()
                .into_iter()
                .collect();
        let mut changed: Vec<String> = Vec::new();
        for schema in &manifest.settings {
            let value = if schema.ty == "bool" {
                if field(&form, &format!("setting_{}", schema.key)) == "on" {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            } else {
                field(&form, &format!("setting_{}", schema.key))
            };
            let current = stored
                .get(&schema.key)
                .cloned()
                .unwrap_or_else(|| schema.default.clone());
            if value != current {
                let _ = db::set_plugin_setting(
                    &conn,
                    project.id,
                    &manifest.id,
                    &schema.key,
                    &value,
                );
                changed.push(schema.key.clone());
            }
        }
        if !changed.is_empty() {
            let _ = db::log_plugin_audit(
                &conn,
                project.id,
                &manifest.id,
                "settings_updated",
                user.id,
                &changed.join(","),
            );
            eprintln!(
                "okuninushi: plugins: '{}' settings updated ({}) for project '{}' by {}",
                manifest.id,
                changed.join(","),
                project.key,
                user.login
            );
        }
    }
    redirect(&format!("/{key}/settings"))
}

/// Update the per-project AI permission toggles (DESIGN.md 5.7).
/// Project admins only; both toggles default to allowed.
pub async fn update_ai_settings(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    if role != "admin" {
        return forbidden();
    }
    let ai_merge_allowed = field(&form, "ai_merge_allowed") == "on";
    let ai_direct_push_allowed = field(&form, "ai_direct_push_allowed") == "on";
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_project_ai_settings(
            &conn,
            project.id,
            ai_merge_allowed,
            ai_direct_push_allowed,
        );
    }
    redirect(&format!("/{key}/settings"))
}

/// Save the project's PR body template. Project admins
/// only; an empty body removes the template.
pub async fn update_pr_template(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    if role != "admin" {
        return forbidden();
    }
    let body = field(&form, "body");
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_pr_template(&conn, project.id, &body, user.id);
    }
    redirect(&format!("/{key}/settings"))
}

/// Save one repository's merge approval rule. Project
/// admins only; the repository must belong to the project.
pub async fn update_merge_rule(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    if role != "admin" {
        return forbidden();
    }
    let repo_id: i64 = field(&form, "repository_id").parse().unwrap_or(0);
    let required: i64 = field(&form, "required_approvals").parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        let belongs = db::repo_by_id(&conn, repo_id)
            .ok()
            .flatten()
            .map(|r| r.project_id == project.id)
            .unwrap_or(false);
        if !belongs {
            return forbidden();
        }
        let _ = db::set_merge_rule(&conn, repo_id, required, user.id);
    }
    redirect(&format!("/{key}/settings"))
}

/// Change one repository's default branch (DESIGN.md 5.46).
/// Project admins only. The submitted branch must exist in the
/// on-disk repository; the bare repository's HEAD symref and the
/// recorded default are moved together, and a failure halfway
/// rolls the symref back so the two never disagree. An invalid
/// submission is dropped silently back to the settings page, the
/// same no-error-surface style as the other settings forms.
pub async fn update_default_branch(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    if role != "admin" {
        return forbidden();
    }
    let repo_id: i64 = field(&form, "repository_id").parse().unwrap_or(0);
    let branch = field(&form, "branch").to_string();
    let repo = {
        let conn = state.db.lock().unwrap();
        db::repo_by_id(&conn, repo_id)
            .ok()
            .flatten()
            .filter(|r| r.project_id == project.id)
    };
    if let Some(repo) = repo {
        if branch != repo.default_branch {
            let disk = state.config.repos_dir.join(&repo.disk_path);
            if git_ops::list_branches(&disk).iter().any(|b| *b == branch) {
                let old_head = git_ops::head_branch(&disk);
                if git_ops::set_head_branch(&disk, &branch).is_ok() {
                    let conn = state.db.lock().unwrap();
                    if db::set_default_branch(&conn, repo.id, &branch).is_err() {
                        // Roll the symref back so HEAD and the
                        // recorded default stay in agreement.
                        if let Some(old) = old_head {
                            let _ = git_ops::set_head_branch(&disk, &old);
                        }
                    }
                }
            }
        }
    }
    redirect(&format!("/{key}/settings"))
}

pub async fn add_member(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    if role != "admin" {
        return forbidden();
    }
    let member_role = field(&form, "role");
    if !["admin", "developer", "viewer"].contains(&member_role.as_str()) {
        return forbidden();
    }
    let login = field(&form, "login");
    {
        let conn = state.db.lock().unwrap();
        if let Ok(Some(target)) = db::user_by_login(&conn, login.trim()) {
            let _ = db::add_member(&conn, project.id, target.id, &member_role);
        }
    }
    redirect(&format!("/{key}/settings"))
}

/// Remove a member from a project (DESIGN.md 5.46). Project
/// admins only. The project's last remaining admin cannot be
/// removed (which also covers a sole admin removing themselves);
/// such a submission is dropped silently back to the settings
/// page, the same no-error-surface style as the other settings
/// forms. Authorship of the member's issues, comments and
/// commits is unaffected.
pub async fn remove_member(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    if role != "admin" {
        return forbidden();
    }
    let target_id: i64 = field(&form, "user_id").parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        let members = db::members_with_ids(&conn, project.id).unwrap_or_default();
        let target = members.iter().find(|(uid, _, _, _)| *uid == target_id);
        if let Some((_, _, _, target_role)) = target {
            let admin_count = members.iter().filter(|(_, _, _, r)| r == "admin").count();
            if !(target_role == "admin" && admin_count <= 1) {
                let _ = db::remove_member(&conn, project.id, target_id);
            }
        }
    }
    redirect(&format!("/{key}/settings"))
}

pub async fn create_repo(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = match load_project_for(&state, &user, &key) {
        Some(v) => v,
        None => return not_found(),
    };
    // Repository creation is an admin operation: the project page only
    // shows the form to admins, and the role model in docs/security.md
    // §2.2 assigns it to admin. The handler used to also accept
    // developer; aligned to admin (docs/security.md R-5).
    if role != "admin" {
        return forbidden();
    }
    let name = field(&form, "name").trim().to_string();
    if !futsunushi::valid_slug(&name) {
        return forbidden();
    }
    let disk_rel = format!("{key}/{name}.git");
    let disk_abs = state.config.repos_dir.join(&disk_rel);
    let exists = {
        let conn = state.db.lock().unwrap();
        db::repo_by_name(&conn, project.id, &name).ok().flatten().is_some()
    };
    if exists {
        return redirect(&format!("/{key}/settings"));
    }
    if let Err(e) = git_ops::init_bare(&disk_abs, "main") {
        eprintln!("init_bare failed: {e}");
        return Response::text(500, &i18n::t(&user.locale, "repo.create_failed"));
    }
    let conn = state.db.lock().unwrap();
    let _ = db::create_repository(&conn, project.id, &name, &disk_rel, "main");
    redirect(&format!("/{key}/{name}"))
}

// ---------- repository browser ----------

struct BrowseQuery {
    reference: Option<String>,
    path: Option<String>,
}

fn browse_query(req: &Request) -> BrowseQuery {
    BrowseQuery {
        reference: req.query_get("ref").map(|s| s.to_string()),
        path: req.query_get("path").map(|s| s.to_string()),
    }
}

struct RepoCtx {
    user: User,
    project: Project,
    repo: Repository,
    disk: std::path::PathBuf,
    /// The current user's role in the project (admin/developer/viewer).
    role: String,
    /// Fork display data, resolved at load: the source repository
    /// as (project key, repo name) when this repository is a fork
    /// whose source still exists, and how many forks point at
    /// this repository.
    fork_source: Option<(String, String)>,
    fork_count: usize,
}

/// Where a repository page request goes when the repository is
/// not at the requested address but a `repo-move` redirect was
/// recorded for it: members of the destination
/// project are guided to the new address — GET/HEAD requests with
/// a 301 that keeps the sub-path and query string, other methods
/// with a notice page linking there (a redirect cannot carry a
/// submitted form). Everyone else keeps the plain 404, so the
/// move does not leak the repository's new home to non-members.
pub(crate) fn moved_repo_response(
    state: &AppState,
    req: &Request,
    user: &User,
    key: &str,
    repo_name: &str,
) -> Response {
    let dest_key = {
        let conn = state.db.lock().unwrap();
        db::repo_redirect_target(&conn, key, repo_name)
            .ok()
            .flatten()
    };
    if let Some(dest_key) = dest_key {
        if load_project_for(state, user, &dest_key).is_some() {
            let suffix = req
                .path
                .strip_prefix(&format!("/{key}"))
                .unwrap_or("")
                .split('/')
                .map(|seg| url_encode(seg, false))
                .collect::<Vec<_>>()
                .join("/");
            let mut url = format!("/{dest_key}{suffix}");
            if !req.query.is_empty() {
                let qs = req
                    .query
                    .iter()
                    .map(|(k, v)| {
                        format!("{}={}", url_encode(k, true), url_encode(v, true))
                    })
                    .collect::<Vec<_>>()
                    .join("&");
                url.push('?');
                url.push_str(&qs);
            }
            if req.method == "GET" || req.method == "HEAD" {
                return Response::text(301, "").header("location", &url);
            }
            let csrf = futsunushi::csrf_token(&req.headers);
            let body = format!(
                "<h1>{}</h1><p>{}</p><p><a href=\"{}\">{} / {}</a></p>",
                esc(&i18n::t(&user.locale, "repo.moved_title")),
                esc(&i18n::t(&user.locale, "repo.moved_body")),
                esc(&url),
                esc(&dest_key),
                esc(repo_name),
            );
            return page(
                &i18n::t(&user.locale, "repo.moved_title"),
                Some(user),
                &csrf,
                &body,
            );
        }
    }
    not_found()
}

fn load_repo(
    state: &AppState,
    req: &Request,
    key: &str,
    repo_name: &str,
) -> Result<RepoCtx, Response> {
    let user = require_user(state, &req.headers)?;
    let (project, role) = match load_project_for(state, &user, key) {
        Some(pr) => pr,
        None => return Err(moved_repo_response(state, req, &user, key, repo_name)),
    };
    let repo = {
        let conn = state.db.lock().unwrap();
        db::repo_by_name(&conn, project.id, repo_name).ok().flatten()
    };
    let repo = match repo {
        Some(r) => r,
        None => return Err(moved_repo_response(state, req, &user, key, repo_name)),
    };
    let (fork_source, fork_count) = {
        let conn = state.db.lock().unwrap();
        let source = db::fork_source(&conn, repo.id)
            .ok()
            .flatten()
            .and_then(|src| {
                db::project_by_id(&conn, src.project_id)
                    .ok()
                    .flatten()
                    .map(|p| (p.key, src.name.clone()))
            });
        let count = db::forks_of(&conn, repo.id).map(|v| v.len()).unwrap_or(0);
        (source, count)
    };
    let disk = state.config.repos_dir.join(&repo.disk_path);
    Ok(RepoCtx {
        user,
        project,
        repo,
        disk,
        role,
        fork_source,
        fork_count,
    })
}

/// Breadcrumbs inside a repository
/// （プロジェクト / {project} / {repo} / tail…).
fn repo_crumbs(ctx: &RepoCtx, tail: Vec<(String, String)>) -> String {
    let mut items = vec![(
        ctx.repo.name.clone(),
        format!("/{}/{}", ctx.project.key, ctx.repo.name),
    )];
    items.extend(tail);
    project_crumbs(&ctx.user.locale, &ctx.project, items)
}

/// The branch switcher in the repository header (GitHub pattern):
/// a GET form whose `<select name="ref">` carries the branch in the
/// same `?ref=` query parameter the tree/blob/commits pages already
/// read. `action` is the page the switch lands on (the tree page
/// for most callers, so the switch never strands the reader on a
/// page that has no branch of its own), and `path` — when given —
/// rides along as a hidden field so switching branches inside a
/// directory or on a file keeps the reader at the same path. With
/// JavaScript, choosing a branch submits the form at once (the
/// branch-switch hook in /assets/nav.js); without it, the submit
/// button does the same job and the CSS keeps it visible. A
/// repository with no branches renders nothing here.
fn branch_switch(ctx: &RepoCtx, refname: &str, action: &str, path: Option<&str>) -> String {
    let branches = git_ops::list_branches(&ctx.disk);
    if branches.is_empty() {
        return String::new();
    }
    let mut opts = String::new();
    for b in &branches {
        let sel = if b == refname { " selected" } else { "" };
        opts.push_str(&format!("<option value=\"{}\"{}>{}</option>", esc(b), sel, esc(b)));
    }
    // Tags: when the repository has tags, they join
    // the same switcher in their own <optgroup>, submitting the tag
    // name as `?ref=` exactly like a branch — the tree/blob/commits
    // handlers resolve any ref, not just branches. A repository
    // without tags renders the switcher exactly as before (no
    // extra UI). When a branch and a tag share a name, the branch
    // option wins the `selected` mark and git resolves the name to
    // the branch, matching `git rev-parse` ambiguity rules.
    let tags = git_ops::list_tags(&ctx.disk);
    if !tags.is_empty() {
        let lang0 = &ctx.user.locale;
        let mut branch_opts = String::new();
        for b in &branches {
            let sel = if b == refname { " selected" } else { "" };
            branch_opts.push_str(&format!(
                "<option value=\"{}\"{}>{}</option>",
                esc(b),
                sel,
                esc(b)
            ));
        }
        let mut tag_opts = String::new();
        for t in &tags {
            let sel = if t == refname && !branches.iter().any(|b| b == t) {
                " selected"
            } else {
                ""
            };
            tag_opts.push_str(&format!(
                "<option value=\"{}\"{}>{}</option>",
                esc(t),
                sel,
                esc(t)
            ));
        }
        opts = format!(
            "<optgroup label=\"{}\">{}</optgroup><optgroup label=\"{}\">{}</optgroup>",
            esc(&i18n::t(lang0, "repo.branches")),
            branch_opts,
            esc(&i18n::t(lang0, "repo.tags")),
            tag_opts
        );
    }
    let select = format!("<select name=\"ref\" data-branch-switch>{}</select>", opts);
    let hidden = match path {
        Some(p) if !p.is_empty() => format!(
            "<input type=\"hidden\" name=\"path\" value=\"{}\">",
            esc(p)
        ),
        _ => String::new(),
    };
    let lang = &ctx.user.locale;
    format!(
        "<form method=\"get\" action=\"{}\" class=\"branch-switch\">\
         <label>{}</label>{}<button type=\"submit\">{}</button></form>",
        esc(action),
        i18n::tf(lang, "repo.branch_label", &[("options", &select)]),
        hidden,
        i18n::t(lang, "repo.branch_go")
    )
}

/// The (HTTPS, SSH) clone URLs for one repository, as shown in
/// the clone popover. The HTTPS URL keeps the request's Host
/// header verbatim (port included) and uses the https scheme
/// only when the request effectively arrived over HTTPS; the
/// SSH URL drops the port from the host and uses the plain
/// `git@host:path` form for the standard port 22, the explicit
/// `ssh://git@host:port/path` form otherwise. A missing Host
/// header falls back to "localhost".
fn clone_urls(state: &AppState, req: &Request, key: &str, repo: &str) -> (String, String) {
    let host = req
        .headers
        .get("host")
        .map(|h| h.trim())
        .filter(|h| !h.is_empty())
        .unwrap_or("localhost");
    let scheme = if futsunushi::request_is_https(state, req) {
        "https"
    } else {
        "http"
    };
    let https_url = format!("{scheme}://{host}/{key}/{repo}.git");
    // Strip the port from the host for SSH: a bracketed IPv6
    // literal keeps its brackets, a plain host keeps the part
    // before the first ':'.
    let ssh_host = if host.starts_with('[') {
        match host.find(']') {
            Some(end) => &host[..=end],
            None => host,
        }
    } else {
        host.split(':').next().unwrap_or(host)
    };
    let ssh_url = if state.config.ssh_port == 22 {
        format!("git@{ssh_host}:{key}/{repo}.git")
    } else {
        format!(
            "ssh://git@{ssh_host}:{}/{key}/{repo}.git",
            state.config.ssh_port
        )
    };
    (https_url, ssh_url)
}

/// The repository section navigation (underline tabs): tree,
/// commit history, branches, tags
/// (always shown), pull requests and code search, with the
/// delete entry shown to project admins only. `active` is one
/// of "tree" / "commits" / "branches" / "tags" / "pulls" /
/// "search" / "delete" (or "" for none); the commit-history
/// entry carries the current ref.
pub(crate) fn repo_nav_html(
    lang: &str,
    key: &str,
    repo: &str,
    role: &str,
    active: &str,
    refname: &str,
) -> String {
    let item = |id: &str, href: &str, label_key: &str| -> String {
        let (cls, cur) = if id == active {
            (" class=\"active\"", " aria-current=\"page\"")
        } else {
            ("", "")
        };
        format!(
            "<a href=\"{}\"{}{}>{}</a>",
            esc(href),
            cls,
            cur,
            esc(&i18n::t(lang, label_key))
        )
    };
    let key_e = esc(key);
    let repo_e = esc(repo);
    let mut out = format!(
        "<nav class=\"repo-nav\" aria-label=\"{}\">",
        esc(&i18n::t(lang, "repo.nav"))
    );
    out.push_str(&item("tree", &format!("/{key_e}/{repo_e}"), "repo.tree"));
    out.push_str(&item(
        "commits",
        &format!(
            "/{key_e}/{repo_e}/commits?ref={}",
            url_encode(refname, false)
        ),
        "repo.commits",
    ));
    out.push_str(&item(
        "branches",
        &format!("/{key_e}/{repo_e}/branches"),
        "repo.branches",
    ));
    out.push_str(&item("tags", &format!("/{key_e}/{repo_e}/tags"), "repo.tags"));
    out.push_str(&item(
        "releases",
        &format!("/{key_e}/{repo_e}/releases"),
        "repo.releases",
    ));
    out.push_str(&item(
        "pulls",
        &format!("/{key_e}/{repo_e}/pulls"),
        "repo.pulls",
    ));
    out.push_str(&item(
        "search",
        &format!("/{key_e}/{repo_e}/search"),
        "repo.search",
    ));
    if role == "admin" {
        out.push_str(&item(
            "delete",
            &format!("/{key_e}/{repo_e}/delete"),
            "repo.delete",
        ));
    }
    out.push_str("</nav>");
    out
}

/// The clone button and its popover panel: HTTPS / SSH tabs,
/// one read-only input per protocol and a copy button whose
/// `data-copied` attribute carries the "copied" label. The
/// behaviour lives in /assets/nav.js; without it the panel
/// stays hidden and the URLs remain reachable through the
/// empty-repository instructions.
fn clone_box_html(lang: &str, https_url: &str, ssh_url: &str) -> String {
    format!(
        "<div class=\"clone-box\">\
         <button type=\"button\" class=\"clone-toggle\" aria-expanded=\"false\" aria-haspopup=\"true\">{}</button>\
         <div class=\"clone-panel\" hidden>\
         <div class=\"clone-tabs\" role=\"tablist\">\
         <button type=\"button\" class=\"clone-tab active\" data-clone-tab=\"https\">HTTPS</button>\
         <button type=\"button\" class=\"clone-tab\" data-clone-tab=\"ssh\">SSH</button></div>\
         <div class=\"clone-row\">\
         <input type=\"text\" readonly class=\"clone-url\" data-clone-url=\"https\" value=\"{}\">\
         <input type=\"text\" readonly class=\"clone-url\" data-clone-url=\"ssh\" value=\"{}\" hidden>\
         <button type=\"button\" class=\"clone-copy\" data-copied=\"{}\">{}</button>\
         </div></div></div>",
        esc(&i18n::t(lang, "repo.clone")),
        esc(https_url),
        esc(ssh_url),
        esc(&i18n::t(lang, "repo.copied")),
        esc(&i18n::t(lang, "repo.copy"))
    )
}

fn repo_header(
    ctx: &RepoCtx,
    refname: &str,
    switch_action: &str,
    switch_path: Option<&str>,
    active: &str,
    clone_urls: &(String, String),
) -> String {
    let lang = &ctx.user.locale;
    // Fork line: where this repository was forked from (when it
    // is one), how many forks it has, and the fork / sync
    // actions. Relations are keyed by repository id, so renames
    // and project moves never break them.
    let mut fork_line = String::new();
    if let Some((src_key, src_name)) = &ctx.fork_source {
        fork_line.push_str(&format!(
            "<p class=\"muted\">{} <a href=\"/{}/{}\">{}/{}</a>",
            esc(&i18n::t(lang, "repo.forked_from")),
            esc(src_key),
            esc(src_name),
            esc(src_key),
            esc(src_name),
        ));
        if ctx.role == "admin" || ctx.role == "developer" {
            fork_line.push_str(&format!(
                " · <a href=\"/{}/{}/sync\">{}</a>",
                esc(&ctx.project.key),
                esc(&ctx.repo.name),
                esc(&i18n::t(lang, "repo.sync")),
            ));
        }
        fork_line.push_str("</p>");
    }
    fork_line.push_str(&format!(
        "<p class=\"muted\"><a href=\"/{}/{}/forks\">{}</a> · \
         <a href=\"/{}/{}/fork\">{}</a></p>",
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        esc(&i18n::tf(
            lang,
            "repo.forks.count",
            &[("count", &ctx.fork_count.to_string())],
        )),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        esc(&i18n::t(lang, "repo.fork")),
    ));
    format!(
        "<h1><a href=\"/{}\">{}</a> / {}</h1>{}{}{}{}",
        esc(&ctx.project.key),
        esc(&ctx.project.name),
        esc(&ctx.repo.name),
        fork_line,
        branch_switch(ctx, refname, switch_action, switch_path),
        clone_box_html(lang, &clone_urls.0, &clone_urls.1),
        repo_nav_html(
            lang,
            &ctx.project.key,
            &ctx.repo.name,
            &ctx.role,
            active,
            refname
        )
    )
}

fn empty_repo_page(
    ctx: &RepoCtx,
    csrf: &str,
    sidebar: &str,
    clone_urls: &(String, String),
) -> Response {
    let tree_action = format!(
        "/{}/{}/tree",
        esc(&ctx.project.key),
        esc(&ctx.repo.name)
    );
    let body = format!(
        "{}{}<div class=\"blankslate\"><p>{}</p>\
         <pre>git init -b main\ngit remote add origin {}\ngit add . &amp;&amp; git commit -m \"first commit\"\ngit push -u origin main</pre></div>",
        repo_crumbs(ctx, vec![]),
        repo_header(
            ctx,
            &ctx.repo.default_branch,
            &tree_action,
            None,
            "tree",
            clone_urls
        ),
        i18n::t(&ctx.user.locale, "repo.empty"),
        esc(&clone_urls.0)
    );
    page_project(&ctx.repo.name.clone(), Some(&ctx.user), csrf, &body, sidebar.to_string())
}

/// Rewrite the link and image destinations of a README source
/// so relative references resolve inside the repository
/// browser: images go to the raw route, destinations ending in
/// `/` go to the tree, everything else relative goes to the
/// blob page. Absolute URLs (anything containing `://`),
/// `mailto:`, `#anchors` and root-relative destinations are
/// left untouched, as is a relative path whose `..` components
/// would climb above the repository root. Relative paths are
/// normalised against the repository root (`.` and `./` are
/// dropped, `..` pops one component).
fn rewrite_readme_links(src: &str, key: &str, repo: &str, refname: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let is_image = src[i..].starts_with("![") && !src[i..].starts_with("![[");
        let is_link = bytes[i] == b'[';
        if is_image || is_link {
            let bracket = if is_image { i + 1 } else { i };
            let parsed = src[bracket..].find("](").and_then(|rel| {
                let text_end = bracket + rel;
                src[text_end + 2..]
                    .find(')')
                    .map(|rel2| (text_end, text_end + 2 + rel2))
            });
            if let Some((text_end, dest_end)) = parsed {
                let dest = &src[text_end + 2..dest_end];
                match rewrite_readme_dest(dest, is_image, key, repo, refname) {
                    Some(new_dest) => {
                        out.push_str(&src[i..text_end + 2]);
                        out.push_str(&new_dest);
                        out.push(')');
                    }
                    None => {
                        out.push_str(&src[i..=dest_end]);
                    }
                }
                i = dest_end + 1;
                continue;
            }
        }
        // Copy one UTF-8 character.
        let ch_len = if bytes[i] < 0x80 {
            1
        } else if bytes[i] >> 5 == 0b110 {
            2
        } else if bytes[i] >> 4 == 0b1110 {
            3
        } else {
            4
        };
        out.push_str(&src[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// The rewritten form of one README destination, or None when
/// the destination must be left as written.
fn rewrite_readme_dest(
    dest: &str,
    is_image: bool,
    key: &str,
    repo: &str,
    refname: &str,
) -> Option<String> {
    if dest.is_empty()
        || dest.contains("://")
        || dest.starts_with("mailto:")
        || dest.starts_with('#')
        || dest.starts_with('/')
        || dest.contains(' ')
        || dest.contains('"')
    {
        return None;
    }
    let is_dir = dest.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in dest.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                // Climbing above the repository root: leave the
                // destination untouched.
                parts.pop()?;
            }
            _ => parts.push(seg),
        }
    }
    let normalized = parts.join("/");
    let ref_enc = url_encode(refname, false);
    let path_enc = url_encode(&normalized, true);
    if is_image {
        Some(format!("/{key}/{repo}/raw?ref={ref_enc}&path={path_enc}"))
    } else if is_dir {
        Some(format!("/{key}/{repo}/tree?ref={ref_enc}&path={path_enc}"))
    } else {
        Some(format!("/{key}/{repo}/blob?ref={ref_enc}&path={path_enc}"))
    }
}

/// Serve one repository file raw. Two audiences: the image
/// references a rendered README makes (image extensions, shown
/// inline), and the blob page's Raw / Download actions (any
/// file; text is served as text/plain, everything else as
/// application/octet-stream, and `?download=1` adds an attachment
/// disposition). The strict CSP + nosniff headers stay, so even
/// an HTML file in a repository is never rendered as a page from
/// this origin. Missing files answer 404.
pub async fn raw_file(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let ctx = match load_repo(&state, &req, &key, &repo_name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let path = match req.query_get("path") {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => return not_found(),
    };
    if !git_ops::valid_repo_path(&path) {
        return not_found();
    }
    let ext = path
        .rsplit('.')
        .next()
        .filter(|_| path.contains('.'))
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_text = !matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico"
            | "avif" | "zip" | "gz" | "tar" | "pdf" | "exe" | "bin" | "woff"
            | "woff2" | "ttf" | "mp3" | "mp4" | "wasm"
    );
    let content_type = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "pdf" => "application/pdf",
        _ if is_text => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    let refname = req
        .query_get("ref")
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| ctx.repo.default_branch.clone());
    let bytes = match git_ops::read_blob(&ctx.disk, &refname, &path) {
        Ok(b) => b,
        Err(_) => return not_found(),
    };
    // Binary payloads that are not known-safe types are only
    // served as downloads, never inline.
    let download = req.query_get("download").map(|v| v == "1").unwrap_or(false)
        || (!is_text && !matches!(ext.as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico" | "avif" | "pdf"));
    let mut resp = Response::bytes(200, content_type, bytes)
        .header("X-Content-Type-Options", "nosniff")
        .header("Content-Security-Policy", "default-src 'none'; sandbox");
    if download {
        let base = path.rsplit('/').next().unwrap_or("file");
        let safe: String = base
            .chars()
            .filter(|c| *c != '"' && *c != '\\' && !c.is_control())
            .collect();
        resp = resp.header(
            "Content-Disposition",
            &format!("attachment; filename=\"{safe}\""),
        );
    }
    resp
}

pub async fn repo_home(state: AppState, req: Request) -> Response {
    // The repository home is the tree at the root; it honours
    // `?ref=` like the tree page (before this, a
    // tag name in `?ref=` was silently ignored here and the
    // default branch was shown instead).
    let q = BrowseQuery {
        reference: req.query_get("ref").map(|s| s.to_string()),
        path: None,
    };
    tree_inner(&state, &req, &q)
}

pub async fn tree_page(state: AppState, req: Request) -> Response {
    let q = browse_query(&req);
    tree_inner(&state, &req, &q)
}

fn tree_inner(state: &AppState, req: &Request, q: &BrowseQuery) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let ctx = match load_repo(state, req, &key, &repo_name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let clones = clone_urls(state, req, &key, &repo_name);
    let refname = q
        .reference
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ctx.repo.default_branch.clone());
    if !git_ops::ref_exists(&ctx.disk, &refname) {
        let sidebar = project_sidebar(state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
        return empty_repo_page(&ctx, &csrf, &sidebar, &clones);
    }
    let path = q.path.clone().unwrap_or_default();
    if !path.is_empty() && !git_ops::valid_repo_path(&path) {
        return not_found();
    }
    let entries = match git_ops::list_tree(&ctx.disk, &refname, &path) {
        Ok(e) => e,
        Err(_) => return not_found(),
    };
    // GitHub-style browsing context: the newest commit for this
    // directory (the bar over the listing) and, per entry, the
    // newest commit that touched it — the latter from ONE
    // directory-scoped history walk, never one query per row.
    let entry_names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
    let entry_commits =
        git_ops::last_commits_for_entries(&ctx.disk, &refname, &path, &entry_names);
    let head_commit = git_ops::last_commit_for_path(&ctx.disk, &refname, &path);
    let lang = &ctx.user.locale;
    let commit_bar = match &head_commit {
        Some(c) => format!(
            "<div class=\"commit-bar\"><span class=\"commit-author\">{}</span> \
             <a class=\"commit-subject\" href=\"/{}/{}/commit/{}\">{}</a> \
             <span class=\"commit-right\"><a href=\"/{}/{}/commit/{}\"><code>{}</code></a> \
             <span class=\"muted\">{}</span></span></div>",
            esc(&c.author),
            esc(&key),
            esc(&repo_name),
            esc(&c.sha),
            esc(&c.subject),
            esc(&key),
            esc(&repo_name),
            esc(&c.sha),
            esc(&c.sha.chars().take(7).collect::<String>()),
            esc(&fmt_ago(lang, c.timestamp)),
        ),
        None => String::new(),
    };
    // Path trail inside the repository (the Redmine repository
    // breadcrumb pattern), rendered with the shared breadcrumb
    // component: root first, then each path segment linked by its
    // cumulative path, the current directory last.
    let mut path_items: Vec<(String, String)> = vec![(
        i18n::t(&ctx.user.locale, "repo.root"),
        format!(
            "/{}/{}/tree?ref={}",
            key,
            repo_name,
            url_encode(&refname, false)
        ),
    )];
    if !path.is_empty() {
        let mut acc = String::new();
        for seg in path.split('/') {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            path_items.push((
                seg.to_string(),
                format!(
                    "/{}/{}/tree?ref={}&path={}",
                    key,
                    repo_name,
                    url_encode(&refname, false),
                    url_encode(&acc, true)
                ),
            ));
        }
    }
    let crumbs = repo_crumbs(&ctx, path_items);
    // Entry icons are inline SVG in the currentColor family (the
    // GitHub file-browser convention), not emoji, so the tree reads
    // in the same visual language as the rest of the UI. Decorative:
    // the entry name next to them carries the meaning.
    const DIR_ICON: &str = "<svg class=\"tree-icon dir\" width=\"16\" height=\"16\" viewBox=\"0 0 16 16\" fill=\"currentColor\" aria-hidden=\"true\"><path d=\"M1.75 1A1.75 1.75 0 0 0 0 2.75v10.5C0 14.216.784 15 1.75 15h12.5A1.75 1.75 0 0 0 16 13.25v-8.5A1.75 1.75 0 0 0 14.25 3H7.5a.25.25 0 0 1-.2-.1l-.9-1.2C6.07 1.26 5.55 1 5 1H1.75Z\"/></svg>";
    const FILE_ICON: &str = "<svg class=\"tree-icon\" width=\"16\" height=\"16\" viewBox=\"0 0 16 16\" fill=\"currentColor\" aria-hidden=\"true\"><path d=\"M2 1.75C2 .784 2.784 0 3.75 0h6.586c.464 0 .909.184 1.237.513l2.914 2.914c.329.328.513.773.513 1.237v9.586A1.75 1.75 0 0 1 13.25 16h-9.5A1.75 1.75 0 0 1 2 14.25Zm1.75-.25a.25.25 0 0 0-.25.25v12.5c0 .138.112.25.25.25h9.5a.25.25 0 0 0 .25-.25V6h-2.75A1.75 1.75 0 0 1 9 4.25V1.5Zm6.75.062V4.25c0 .138.112.25.25.25h2.688l-.011-.013-2.914-2.914Z\"/></svg>";
    let mut rows = String::new();
    for e in &entries {
        let child_path = if path.is_empty() {
            e.name.clone()
        } else {
            format!("{path}/{}", e.name)
        };
        let (icon, kind_path) = if e.kind == "tree" {
            (DIR_ICON, "tree")
        } else {
            (FILE_ICON, "blob")
        };
        let (msg_cell, time_cell) = match entry_commits.get(&e.name) {
            Some(c) => (
                format!(
                    "<a href=\"/{}/{}/commit/{}\">{}</a>",
                    esc(&key),
                    esc(&repo_name),
                    esc(&c.sha),
                    esc(&c.subject)
                ),
                esc(&fmt_ago(lang, c.timestamp)),
            ),
            None => (String::new(), String::new()),
        };
        rows.push_str(&format!(
            "<tr><td>{} <a href=\"/{}/{}/{}?ref={}&path={}\">{}</a></td>\
             <td class=\"tree-msg\">{}</td><td class=\"tree-time\">{}</td></tr>",
            icon,
            esc(&key),
            esc(&repo_name),
            kind_path,
            url_encode(&refname, false),
            url_encode(&child_path, true),
            esc(&e.name),
            msg_cell,
            time_cell
        ));
    }
    // README at the repository root: the first matching entry
    // in the priority order below, matched case-insensitively
    // and read under its real name. Only a blob of at most
    // 256 KB that decodes as UTF-8 is rendered, under the tree.
    let readme_html = if path.is_empty() {
        let readme_name = ["README.md", "README.markdown", "README.mkd", "README"]
            .iter()
            .find_map(|candidate| {
                entries
                    .iter()
                    .find(|e| e.kind == "blob" && e.name.eq_ignore_ascii_case(candidate))
                    .map(|e| e.name.clone())
            });
        match readme_name {
            Some(name) => {
                let rendered = git_ops::read_blob(&ctx.disk, &refname, &name)
                    .ok()
                    .filter(|bytes| bytes.len() <= 256 * 1024)
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .map(|text| {
                        let rewritten =
                            rewrite_readme_links(&text, &key, &repo_name, &refname);
                        let lctx = {
                            let conn = state.db.lock().unwrap();
                            let wiki_titles: HashSet<String> =
                                db::list_wiki_pages(&conn, ctx.project.id)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|p| p.title)
                                    .collect();
                            let issue_numbers: HashSet<i64> =
                                db::all_issues(&conn, ctx.project.id)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|i| i.number)
                                    .collect();
                            crate::markdown::LinkCtx {
                                project_key: ctx.project.key.clone(),
                                wiki_titles,
                                issue_numbers,
                                page_title: None,
                                attachments: HashMap::new(),
                            }
                        };
                        crate::markdown::render_markdown_linked(&rewritten, &lctx)
                    });
                match rendered {
                    Some(html) => format!(
                        "<section class=\"readme\"><h2 class=\"readme-title\">{}</h2>\
                         <div class=\"readme-body\">{}</div></section>",
                        esc(&name),
                        html
                    ),
                    None => String::new(),
                }
            }
            None => String::new(),
        }
    } else {
        String::new()
    };
    let tree_action = format!("/{}/{}/tree", esc(&key), esc(&repo_name));
    let sidebar = project_sidebar(state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}{}<table class=\"tree-list\">{}</table>{}",
        repo_header(&ctx, &refname, &tree_action, Some(&path), "tree", &clones),
        crumbs,
        commit_bar,
        rows,
        readme_html
    );
    page_project(&ctx.repo.name.clone(), Some(&ctx.user), &csrf, &body, sidebar)
}

pub async fn blob_page(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let ctx = match load_repo(&state, &req, &key, &repo_name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let q = browse_query(&req);
    let refname = q
        .reference
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ctx.repo.default_branch.clone());
    let path = q.path.clone().unwrap_or_default();
    if path.is_empty() || !git_ops::valid_repo_path(&path) {
        return not_found();
    }
    // Path trail: directories link to the tree at their cumulative
    // path, the file itself is the current item.
    let mut path_items: Vec<(String, String)> = Vec::new();
    {
        let segs: Vec<&str> = path.split('/').collect();
        let mut acc = String::new();
        for (idx, seg) in segs.iter().enumerate() {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            let kind = if idx + 1 == segs.len() { "blob" } else { "tree" };
            path_items.push((
                seg.to_string(),
                format!(
                    "/{}/{}/{}?ref={}&path={}",
                    key,
                    repo_name,
                    kind,
                    url_encode(&refname, false),
                    url_encode(&acc, true)
                ),
            ));
        }
    }
    let crumbs = repo_crumbs(&ctx, path_items);
    let blob_action = format!("/{}/{}/blob", esc(&key), esc(&repo_name));
    let sidebar = project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
    let clones = clone_urls(&state, &req, &key, &repo_name);
    let content = match git_ops::read_blob(&ctx.disk, &refname, &path) {
        Ok(c) => c,
        Err(e) => {
            let body = format!(
                "{}{}<p>{}</p>",
                crumbs,
                repo_header(&ctx, &refname, &blob_action, Some(&path), "tree", &clones),
                esc(&e)
            );
            return page_project(&ctx.repo.name.clone(), Some(&ctx.user), &csrf, &body, sidebar.clone());
        }
    };
    // File view as a framed box (GitHub blob pattern): a header bar
    // with the file name and its line/byte meta, then the content
    // with line numbers reusing the diff table's number gutter.
    let lang = &ctx.user.locale;
    // Blob line comments anchor to the commit the ref
    // resolves to right now, so a comment stays attached to the
    // exact file version it was written against.
    let commit_sha = git_ops::resolve_commit(&ctx.disk, &refname).unwrap_or_default();
    let blob_comments = if commit_sha.is_empty() {
        Vec::new()
    } else {
        let conn = state.db.lock().unwrap();
        db::list_blob_comments(&conn, ctx.repo.id, &commit_sha, &path).unwrap_or_default()
    };
    let focus_line: i64 = req.query_get("cline").and_then(|v| v.parse().ok()).unwrap_or(0);
    let file_actions = format!(
        "<span class=\"file-actions\">\
         <a href=\"/{}/{}/raw?ref={}&path={}\">{}</a> \
         <a href=\"/{}/{}/raw?ref={}&path={}&download=1\">{}</a> \
         <a href=\"/{}/{}/blame?ref={}&path={}\">{}</a> \
         <button type=\"button\" class=\"copy-file-btn\" data-url=\"/{}/{}/raw?ref={}&path={}\" \
         data-copied=\"{}\">{}</button></span>",
        esc(&key),
        esc(&repo_name),
        url_encode(&refname, false),
        url_encode(&path, true),
        i18n::t(lang, "blob.raw"),
        esc(&key),
        esc(&repo_name),
        url_encode(&refname, false),
        url_encode(&path, true),
        i18n::t(lang, "blob.download"),
        esc(&key),
        esc(&repo_name),
        url_encode(&refname, false),
        url_encode(&path, true),
        i18n::t(lang, "blob.blame"),
        esc(&key),
        esc(&repo_name),
        url_encode(&refname, false),
        url_encode(&path, true),
        esc(&i18n::t(lang, "repo.copied")),
        i18n::t(lang, "blob.copy"),
    );
    let inner = if content.contains(&0) {
        format!(
            "<div class=\"file-box\"><div class=\"file-head\"><code>{}</code>{}</div>\
             <p class=\"file-note\">{}</p></div>",
            esc(&path),
            file_actions,
            i18n::t(lang, "blob.binary")
        )
    } else {
        let text = String::from_utf8_lossy(&content);
        // Syntax highlighting (server-side, per line; unknown
        // file types and oversized files come back plain).
        let highlighted = crate::highlight::highlight_lines(&path, &text);
        let mut rows = String::new();
        let mut count = 0usize;
        for line_html in &highlighted {
            count += 1;
            rows.push_str(&format!(
                "<tr id=\"L{}\"><td class=\"ln\"><a href=\"#L{}\">{}</a></td><td class=\"code\">{} \
                 <a class=\"line-comment-link\" href=\"/{}/{}/blob?ref={}&path={}&cline={}#blob-comments\" \
                 title=\"{}\">💬</a></td></tr>",
                count,
                count,
                count,
                line_html,
                esc(&key),
                esc(&repo_name),
                url_encode(&refname, false),
                url_encode(&path, true),
                count,
                i18n::t(lang, "blob.comment.add")
            ));
        }
        let meta = i18n::tf(
            lang,
            "blob.meta",
            &[
                ("lines", &count.to_string()),
                ("bytes", &content.len().to_string()),
            ],
        );
        format!(
            "<div class=\"file-box\"><div class=\"file-head\"><code>{}</code>\
             <span class=\"file-meta\">{}</span>{}</div>\
             <div class=\"file-scroll\"><table class=\"diff\">{}</table></div></div>",
            esc(&path),
            esc(&meta),
            file_actions,
            rows
        )
    };
    // The comments section under the file box: grouped
    // by line, with the new-comment form when a line was picked
    // through its 💬 link, and a delete button on one's own rows.
    let comments_html = {
        let mut s = format!(
            "<h2 id=\"blob-comments\">{}</h2>",
            i18n::t(lang, "blob.comments.title")
        );
        if blob_comments.is_empty() && focus_line == 0 {
            s.push_str(&format!("<p>{}</p>", i18n::t(lang, "blob.comments.empty")));
        }
        {
            let conn = state.db.lock().unwrap();
            let mut current_line = 0i64;
            for c in &blob_comments {
                if c.line != current_line {
                    current_line = c.line;
                    s.push_str(&format!(
                        "<h3>{} {}</h3>",
                        i18n::t(lang, "blob.comments.line"),
                        c.line
                    ));
                }
                let author = db::user_by_id(&conn, c.user_id)
                    .ok()
                    .flatten()
                    .map(|u| {
                        let mut s = esc(&user_label_text(&u.display_name, &u.login));
                        if u.is_ai {
                            s.push(' ');
                            s.push_str(AI_BADGE);
                        }
                        s
                    })
                    .unwrap_or_default();
                let delete_form = if c.user_id == ctx.user.id {
                    format!(
                        "<form method=\"post\" action=\"/{}/{}/blob/comments/{}/delete\" class=\"inline-form\">\
                         {}<input type=\"hidden\" name=\"sha\" value=\"{}\">\
                         <input type=\"hidden\" name=\"path\" value=\"{}\">\
                         <button type=\"submit\">{}</button></form>",
                        esc(&key),
                        esc(&repo_name),
                        c.id,
                        csrf_field(&csrf),
                        esc(&commit_sha),
                        esc(&path),
                        i18n::t(lang, "common.delete")
                    )
                } else {
                    String::new()
                };
                s.push_str(&format!(
                    "<div class=\"comment\"><p class=\"comment-meta\">{} · {}</p>\
                     <div class=\"comment-body\">{}</div>{}</div>",
                    author,
                    fmt_ts(c.created_at),
                    crate::markdown::render_markdown(&c.body),
                    delete_form
                ));
            }
        }
        if focus_line > 0 && !commit_sha.is_empty() {
            s.push_str(&format!(
                "<form method=\"post\" action=\"/{}/{}/blob/comments\" class=\"vform\">{}\
                 <input type=\"hidden\" name=\"sha\" value=\"{}\">\
                 <input type=\"hidden\" name=\"path\" value=\"{}\">\
                 <input type=\"hidden\" name=\"line\" value=\"{}\">\
                 <p><label>{} {}<br><textarea name=\"body\" rows=\"3\" cols=\"70\" required></textarea></label></p>\
                 <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
                esc(&key),
                esc(&repo_name),
                csrf_field(&csrf),
                esc(&commit_sha),
                esc(&path),
                focus_line,
                i18n::t(lang, "blob.comments.line"),
                focus_line,
                i18n::t(lang, "blob.comment.submit")
            ));
        }
        s
    };
    let body = format!(
        "{}{}{}{}",
        crumbs,
        repo_header(&ctx, &refname, &blob_action, Some(&path), "tree", &clones),
        inner,
        comments_html
    );
    page_project(&ctx.repo.name.clone(), Some(&ctx.user), &csrf, &body, sidebar)
}

/// Blame view for one file: every line annotated with the commit
/// that last touched it (author, short hash linking to the
/// commit page, relative time), grouped so a run of lines from
/// one commit shows its annotation once. One `git blame
/// --porcelain` call per view.
pub async fn blame_page(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let ctx = match load_repo(&state, &req, &key, &repo_name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let q = browse_query(&req);
    let refname = q
        .reference
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ctx.repo.default_branch.clone());
    let path = q.path.clone().unwrap_or_default();
    if path.is_empty() || !git_ops::valid_repo_path(&path) {
        return not_found();
    }
    let lang = &ctx.user.locale;
    let mut path_items: Vec<(String, String)> = Vec::new();
    {
        let segs: Vec<&str> = path.split('/').collect();
        let mut acc = String::new();
        for (idx, seg) in segs.iter().enumerate() {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            let kind = if idx + 1 == segs.len() { "blame" } else { "tree" };
            path_items.push((
                seg.to_string(),
                format!(
                    "/{}/{}/{}?ref={}&path={}",
                    key,
                    repo_name,
                    kind,
                    url_encode(&refname, false),
                    url_encode(&acc, true)
                ),
            ));
        }
    }
    let crumbs = repo_crumbs(&ctx, path_items);
    let blob_action = format!("/{}/{}/blob", esc(&key), esc(&repo_name));
    let sidebar = project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
    let clones = clone_urls(&state, &req, &key, &repo_name);
    let blame = match git_ops::blame(&ctx.disk, &refname, &path) {
        Ok(b) => b,
        Err(e) => {
            let body = format!(
                "{}{}<p>{}</p>",
                crumbs,
                repo_header(&ctx, &refname, &blob_action, Some(&path), "tree", &clones),
                esc(&e)
            );
            return page_project(&ctx.repo.name.clone(), Some(&ctx.user), &csrf, &body, sidebar);
        }
    };
    let text = git_ops::read_blob(&ctx.disk, &refname, &path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let highlighted = crate::highlight::highlight_lines(&path, &text);
    let mut rows = String::new();
    let mut prev_sha = String::new();
    for (i, b) in blame.iter().enumerate() {
        let meta = if b.sha != prev_sha {
            prev_sha = b.sha.clone();
            format!(
                "<span class=\"blame-author\">{}</span> \
                 <a href=\"/{}/{}/commit/{}\"><code>{}</code></a> \
                 <span class=\"muted\">{}</span>",
                esc(&b.author),
                esc(&key),
                esc(&repo_name),
                esc(&b.sha),
                esc(&b.sha.chars().take(7).collect::<String>()),
                esc(&fmt_ago(lang, b.timestamp)),
            )
        } else {
            String::new()
        };
        let code = highlighted
            .get(i)
            .cloned()
            .unwrap_or_else(|| esc(&b.text));
        rows.push_str(&format!(
            "<tr id=\"L{}\"><td class=\"blame-meta\">{}</td>\
             <td class=\"ln\"><a href=\"#L{}\">{}</a></td>\
             <td class=\"code\">{}</td></tr>",
            b.line_no, meta, b.line_no, b.line_no, code
        ));
    }
    let inner = format!(
        "<div class=\"file-box\"><div class=\"file-head\"><code>{}</code>\
         <span class=\"file-actions\"><a href=\"/{}/{}/blob?ref={}&path={}\">{}</a></span></div>\
         <div class=\"file-scroll\"><table class=\"diff blame-table\">{}</table></div></div>",
        esc(&path),
        esc(&key),
        esc(&repo_name),
        url_encode(&refname, false),
        url_encode(&path, true),
        i18n::t(lang, "blob.back_to_file"),
        rows
    );
    let body = format!(
        "{}{}{}",
        crumbs,
        repo_header(&ctx, &refname, &blob_action, Some(&path), "tree", &clones),
        inner
    );
    page_project(&ctx.repo.name.clone(), Some(&ctx.user), &csrf, &body, sidebar)
}

/// Create a blob line comment. The target commit SHA
/// comes from the form the blob page rendered, so the comment
/// anchors to exactly the version the user was reading.
pub async fn blob_comment_submit(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let ctx = match load_repo(&state, &req, &key, &repo_name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let sha = field(&form, "sha");
    let path = field(&form, "path");
    let line: i64 = field(&form, "line").parse().unwrap_or(0);
    let text = field(&form, "body").trim().to_string();
    if sha.is_empty()
        || !git_ops::valid_repo_path(&path)
        || line <= 0
        || text.is_empty()
        || git_ops::resolve_commit(&ctx.disk, &sha).as_deref() != Some(sha.as_str())
    {
        return not_found();
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::create_blob_comment(&conn, ctx.repo.id, &sha, &path, line, ctx.user.id, &text);
    }
    redirect(&format!(
        "/{}/{}/blob?ref={}&path={}#L{}",
        key,
        repo_name,
        url_encode(&sha, false),
        url_encode(&path, true),
        line
    ))
}

/// Delete one's own blob comment; other users' comments
/// answer 404, the same existence-hiding rule as the rest of the
/// site.
pub async fn blob_comment_delete(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let ctx = match load_repo(&state, &req, &key, &repo_name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let id: i64 = req.param("id").unwrap_or("").parse().unwrap_or(0);
    let target = {
        let conn = state.db.lock().unwrap();
        let comment = db::blob_comment_by_id(&conn, id).ok().flatten();
        match comment {
            Some(c) if c.repo_id == ctx.repo.id && c.user_id == ctx.user.id => {
                let _ = db::delete_blob_comment(&conn, id);
                format!(
                    "/{}/{}/blob?ref={}&path={}#blob-comments",
                    key,
                    repo_name,
                    url_encode(&c.commit_sha, false),
                    url_encode(&c.path, true)
                )
            }
            _ => return not_found(),
        }
    };
    redirect(&target)
}

/// In-repository code search: a live `git grep -n` over
/// one branch's tree — no index is kept. The result count and any
/// limit reached are always stated, never silently truncated.
pub async fn code_search_page(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let ctx = match load_repo(&state, &req, &key, &repo_name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = ctx.user.locale.clone();
    let branches = git_ops::list_branches(&ctx.disk);
    let refname = req
        .query_get("ref")
        .filter(|s| branches.iter().any(|b| b == s))
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if branches.iter().any(|b| b == &ctx.repo.default_branch) {
                ctx.repo.default_branch.clone()
            } else {
                branches.first().cloned().unwrap_or_default()
            }
        });
    let query = req.query_get("q").map(|s| s.to_string());
    let fixed = req.query_get("fixed").is_some();
    let icase = req.query_get("icase").is_some();
    let mut branch_opts = String::new();
    for b in &branches {
        let sel = if *b == refname { " selected" } else { "" };
        branch_opts.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            esc(b),
            sel,
            esc(b)
        ));
    }
    let checked = |on: bool| if on { " checked" } else { "" };
    let form = format!(
        "<form method=\"get\" action=\"/{}/{}/search\">\
         <p><label>{} <input name=\"q\" size=\"40\" value=\"{}\"></label> \
         <label>{} <select name=\"ref\">{}</select></label></p>\
         <p><label><input type=\"checkbox\" name=\"fixed\"{}> {}</label> \
         <label><input type=\"checkbox\" name=\"icase\"{}> {}</label> \
         <button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        esc(&key),
        esc(&repo_name),
        i18n::t(&lang, "code_search.query"),
        esc(query.as_deref().unwrap_or("")),
        i18n::t(&lang, "code_search.branch"),
        branch_opts,
        checked(fixed),
        i18n::t(&lang, "code_search.fixed"),
        checked(icase),
        i18n::t(&lang, "code_search.icase"),
        i18n::t(&lang, "code_search.submit")
    );
    let mut results = String::new();
    if let Some(q) = &query {
        if !q.is_empty() && !refname.is_empty() {
            const LIMIT: usize = 200;
            let outcome = git_ops::grep_code(&ctx.disk, &refname, q, fixed, icase, LIMIT);
            if let Some(err) = &outcome.error {
                results.push_str(&format!(
                    "<p class=\"err\" role=\"alert\">{}</p>",
                    i18n::tf(
                        &lang,
                        "code_search.error",
                        &[("message", &esc(err))],
                    )
                ));
            } else {
                results.push_str(&format!(
                    "<p>{}</p>",
                    i18n::tf(
                        &lang,
                        "code_search.total",
                        &[("count", &outcome.total.to_string())],
                    )
                ));
                if outcome.truncated {
                    results.push_str(&format!(
                        "<p>{}</p>",
                        i18n::tf(
                            &lang,
                            "code_search.showing",
                            &[("shown", &outcome.hits.len().to_string())],
                        )
                    ));
                }
                if outcome.total == 0 {
                    results.push_str(&format!(
                        "<p>{}</p>",
                        i18n::t(&lang, "code_search.none")
                    ));
                } else {
                    let mut rows = String::new();
                    for hit in &outcome.hits {
                        let text: String = hit.text.chars().take(300).collect();
                        rows.push_str(&format!(
                            "<tr><td><a href=\"/{}/{}/blob?ref={}&path={}#L{}\"><code>{}</code></a></td>\
                             <td class=\"ln\">{}</td><td class=\"code\">{}</td></tr>",
                            esc(&key),
                            esc(&repo_name),
                            url_encode(&refname, false),
                            url_encode(&hit.path, true),
                            hit.line,
                            esc(&hit.path),
                            hit.line,
                            esc(&text)
                        ));
                    }
                    results.push_str(&format!(
                        "<div class=\"tbl-wrap\"><table class=\"list\">{}</table></div>",
                        rows
                    ));
                }
            }
            // Provider section: a plugin may add
            // definition candidates next to the grep results,
            // under its own heading. Any absence or failure of
            // the provider renders as nothing at all, and the
            // grep results above are unaffected either way.
            if let Some(sha) = git_ops::resolve_commit(&ctx.disk, &refname) {
                results.push_str(&crate::sarutahiko::symbols_section(
                    &state,
                    &ctx.project,
                    &key,
                    &repo_name,
                    &refname,
                    &sha,
                    q,
                    &lang,
                ));
            }
        }
    }
    let crumbs = repo_crumbs(
        &ctx,
        vec![(
            i18n::t(&lang, "repo.search"),
            format!("/{}/{}/search", key, repo_name),
        )],
    );
    let sidebar = project_sidebar(&state, &lang, &ctx.project, &ctx.role, "repos");
    let tree_action = format!("/{}/{}/tree", esc(&key), esc(&repo_name));
    let clones = clone_urls(&state, &req, &key, &repo_name);
    let body = format!(
        "{}{}<h2>{}</h2><p>{}</p>{}{}",
        crumbs,
        repo_header(&ctx, &refname, &tree_action, None, "search", &clones),
        i18n::t(&lang, "code_search.title"),
        i18n::t(&lang, "code_search.hint"),
        form,
        results
    );
    let title = i18n::t(&lang, "code_search.title");
    page_project(&title, Some(&ctx.user), &csrf, &body, sidebar)
}

pub async fn commits_page(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let ctx = match load_repo(&state, &req, &key, &repo_name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let clones = clone_urls(&state, &req, &key, &repo_name);
    let q = browse_query(&req);
    let refname = q
        .reference
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ctx.repo.default_branch.clone());
    if !git_ops::ref_exists(&ctx.disk, &refname) {
        let sidebar = project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
        return empty_repo_page(&ctx, &csrf, &sidebar, &clones);
    }
    let commits = git_ops::list_commits(&ctx.disk, &refname, 100).unwrap_or_default();
    // CI status badges: one batch lookup for the whole
    // page; commits without a pipeline simply show nothing.
    let ci_badges = {
        let shas: Vec<String> = commits.iter().map(|c| c.sha.clone()).collect();
        let conn = state.db.lock().unwrap();
        db::latest_ci_pipelines_for_shas(&conn, ctx.repo.id, &shas).unwrap_or_default()
    };
    let mut rows = String::new();
    for c in &commits {
        let badge = crate::hayatama_web::commit_badge(
            &ctx.user.locale,
            &key,
            &repo_name,
            ci_badges.get(&c.sha),
        );
        rows.push_str(&format!(
            "<tr><td><a href=\"/{}/{}/commit/{}\"><code>{}</code></a>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&key),
            esc(&repo_name),
            esc(&c.sha),
            esc(&c.sha[..c.sha.len().min(8)]),
            badge,
            esc(&c.subject),
            esc(&c.author),
            fmt_ts(c.timestamp)
        ));
    }
    let lang = &ctx.user.locale;
    let crumbs = repo_crumbs(
        &ctx,
        vec![(
            i18n::t(lang, "repo.commits"),
            format!(
                "/{}/{}/commits?ref={}",
                key,
                repo_name,
                url_encode(&refname, false)
            ),
        )],
    );
    let commits_action = format!("/{}/{}/commits", esc(&key), esc(&repo_name));
    let sidebar = project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
        crumbs,
        repo_header(&ctx, &refname, &commits_action, None, "commits", &clones),
        i18n::t(lang, "commits.col.commit"),
        i18n::t(lang, "commits.col.subject"),
        i18n::t(lang, "commits.col.author"),
        i18n::t(lang, "commits.col.date"),
        rows
    );
    let title = i18n::t(lang, "commits.title");
    page_project(&title, Some(&ctx.user), &csrf, &body, sidebar)
}

pub async fn commit_page(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let sha = req.param("sha").unwrap_or("").to_string();
    let ctx = match load_repo(&state, &req, &key, &repo_name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    if !git_ops::is_valid_sha(&sha) {
        return not_found();
    }
    let text = match git_ops::show_commit(&ctx.disk, &sha) {
        Ok(t) => t,
        Err(_) => return not_found(),
    };
    let mut rendered = String::new();
    for line in text.lines() {
        let class = if line.starts_with('+') && !line.starts_with("+++") {
            " class=\"add\""
        } else if line.starts_with('-') && !line.starts_with("---") {
            " class=\"del\""
        } else {
            ""
        };
        rendered.push_str(&format!("<span{}>{}</span>\n", class, esc(line)));
    }
    let lang = &ctx.user.locale;
    let crumbs = repo_crumbs(
        &ctx,
        vec![
            (
                i18n::t(lang, "repo.commits"),
                format!(
                    "/{}/{}/commits?ref={}",
                    key,
                    repo_name,
                    url_encode(&ctx.repo.default_branch, false)
                ),
            ),
            (
                sha[..sha.len().min(8)].to_string(),
                format!("/{}/{}/commit/{}", key, repo_name, sha),
            ),
        ],
    );
    let tree_action = format!("/{}/{}/tree", esc(&key), esc(&repo_name));
    let sidebar = project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
    // CI status badge for this commit.
    let ci_badge = {
        let conn = state.db.lock().unwrap();
        let pipeline = db::latest_ci_pipeline_for_sha(&conn, ctx.repo.id, &sha)
            .ok()
            .flatten();
        crate::hayatama_web::commit_badge(lang, &key, &repo_name, pipeline.as_ref())
    };
    let clones = clone_urls(&state, &req, &key, &repo_name);
    let body = format!(
        "{}{}<h2>{}{}</h2><pre>{}</pre>",
        crumbs,
        repo_header(
            &ctx,
            &ctx.repo.default_branch,
            &tree_action,
            None,
            "commits",
            &clones
        ),
        esc(&i18n::tf(lang, "commit.heading", &[("sha", &sha)])),
        ci_badge,
        rendered
    );
    let title = i18n::t(lang, "commit.title");
    page_project(&title, Some(&ctx.user), &csrf, &body, sidebar)
}

// ---------- API token settings ----------

pub async fn tokens_page(state: AppState, req: Request) -> Response {
    tokens_page_inner(&state, &req, None, &[], "")
}

fn tokens_page_inner(
    state: &AppState,
    req: &Request,
    new_token: Option<&str>,
    errors: &[FormError],
    name_value: &str,
) -> Response {
    let user = match require_user(state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let tokens = {
        let conn = state.db.lock().unwrap();
        db::list_api_tokens(&conn, user.id).unwrap_or_default()
    };
    let lang = &user.locale;
    let mut rows = String::new();
    for (id, name, scopes, last_used, created) in &tokens {
        let last = last_used
            .map(fmt_ts)
            .unwrap_or_else(|| i18n::t(lang, "tokens.never_used"));
        // Show the effective scope: legacy stored values
        // ("git", "") are full access, so label them as such rather
        // than echoing the raw column.
        let scope_label = match futsunushi::token_scope(scopes) {
            futsunushi::TokenScope::Full => i18n::t(lang, "tokens.scope.full"),
            futsunushi::TokenScope::ReadOnly => i18n::t(lang, "tokens.scope.read"),
            futsunushi::TokenScope::GitOnly => i18n::t(lang, "tokens.scope.gitonly"),
        };
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td>\
             <td><form method=\"post\" action=\"/settings/tokens/delete\">{}\
             <input type=\"hidden\" name=\"id\" value=\"{}\"><button type=\"submit\">{}</button></form></td></tr>",
            esc(name),
            esc(&scope_label),
            fmt_ts(*created),
            esc(&last),
            csrf_field(&csrf),
            id,
            i18n::t(lang, "tokens.revoke")
        ));
    }
    let notice = match new_token {
        Some(t) => format!(
            "<div class=\"notice\"><p><strong>{}</strong><br><code>{}</code></p>\
             <p>{}</p></div>",
            i18n::t(lang, "tokens.issued_note"),
            esc(t),
            i18n::t(lang, "tokens.issued_usage")
        ),
        None => String::new(),
    };
    let crumbs = root_crumbs(
        lang,
        vec![
            (i18n::t(lang, "settings.title"), "/settings".to_string()),
            (
                i18n::t(lang, "tokens.title"),
                "/settings/tokens".to_string(),
            ),
        ],
    );
    let body = format!(
        "{}<h1>{}</h1>{}<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{}</table></div>\
         <h2>{}</h2>{}<form method=\"post\" action=\"/settings/tokens\">{}\
         <p><label>{}<br><input id=\"field-name\" name=\"name\" required value=\"{}\"></label>{} \
         <label>{}<br><select name=\"scope\">\
         <option value=\"full\" selected>{}</option>\
         <option value=\"read\">{}</option>\
         <option value=\"git-only\">{}</option></select></label> \
         <button type=\"submit\">{}</button></p></form>",
        crumbs,
        i18n::t(lang, "tokens.title"),
        notice,
        i18n::t(lang, "dashboard.col.name"),
        i18n::t(lang, "tokens.col.scope"),
        i18n::t(lang, "tokens.col.created"),
        i18n::t(lang, "tokens.col.last_used"),
        rows,
        i18n::t(lang, "tokens.new"),
        error_summary(lang, errors),
        csrf_field(&csrf),
        i18n::t(lang, "dashboard.col.name"),
        esc(name_value),
        field_error(errors, "name"),
        i18n::t(lang, "tokens.scope"),
        i18n::t(lang, "tokens.scope.full"),
        i18n::t(lang, "tokens.scope.read"),
        i18n::t(lang, "tokens.scope.gitonly"),
        i18n::t(lang, "tokens.issue")
    );
    let title = i18n::t(lang, "tokens.title");
    page(&title, Some(&user), &csrf, &body)
}

pub async fn create_token(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let name = field(&form, "name");
    // The name was only guarded by the HTML `required` attribute;
    // validate it server-side too and re-render with the error
    // listed.
    if name.trim().is_empty() {
        let errors = vec![FormError::field(
            "name",
            i18n::t(&user.locale, "tokens.error.name_required"),
        )];
        return tokens_page_inner(&state, &req, None, &errors, &name);
    }
    // Scope selection: anything unrecognized falls back
    // to full access, matching the earlier behavior where the
    // stored value was not enforced.
    let scope = match field(&form, "scope").as_str() {
        "read" => "read",
        "git-only" => "git-only",
        _ => "full",
    };
    let raw = format!("okuninushi_{}", futsunushi::random_token());
    {
        let conn = state.db.lock().unwrap();
        let _ = db::create_api_token(
            &conn,
            user.id,
            name.trim(),
            &futsunushi::sha256_hex(&raw),
            scope,
        );
    }
    tokens_page_inner(&state, &req, Some(&raw), &[], "")
}

pub async fn delete_token(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let id: i64 = field(&form, "id").parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_api_token(&conn, user.id, id);
    }
    redirect("/settings/tokens")
}

// ---------- user settings (language) ----------

pub async fn settings_page(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &user.locale;
    let ja_sel = if lang == "ja" { " selected" } else { "" };
    let en_sel = if lang == "en" { " selected" } else { "" };
    let totp_on = {
        let conn = state.db.lock().unwrap();
        db::totp_enabled(&conn, user.id).unwrap_or(false)
    };
    // Notification preferences: the mail address and
    // opt-in for the optional mail copy of notifications.
    let prefs = {
        let conn = state.db.lock().unwrap();
        db::notification_prefs(&conn, user.id).unwrap_or_default()
    };
    let mail_checked = if prefs.mail_enabled { " checked" } else { "" };
    // Display time zone: the user's own setting
    // (empty = the site default shown in the note).
    let tz_spec = {
        let conn = state.db.lock().unwrap();
        db::user_timezone(&conn, user.id).ok().flatten().unwrap_or_default()
    };
    // The note names the *effective* site default: the site
    // setting (admin screen) when one is saved, else the
    // environment value.
    let site_tz = {
        let conn = state.db.lock().unwrap();
        crate::tz::effective_site_default(&conn, &state.config.site_timezone)
    };
    let tz_site_label = if site_tz.spec.is_empty() {
        site_tz.label.clone()
    } else {
        format!("{} ({})", site_tz.spec, site_tz.label)
    };
    let crumbs = root_crumbs(
        lang,
        vec![(i18n::t(lang, "settings.title"), "/settings".to_string())],
    );
    let body = format!(
        "{}<h1>{}</h1>\
         <form method=\"post\" action=\"/settings/language\">{}\
         <p><label>{} <select name=\"locale\">\
         <option value=\"ja\"{}>{}</option>\
         <option value=\"en\"{}>English</option>\
         </select></label> <button type=\"submit\">{}</button></p></form>\
         <form method=\"post\" action=\"/settings/timezone\">{}\
         <p><label>{} <input id=\"field-timezone\" name=\"timezone\" value=\"{}\" size=\"20\" list=\"tz-suggestions\" placeholder=\"Asia/Tokyo\">\
         <datalist id=\"tz-suggestions\">\
         <option value=\"Asia/Tokyo\"></option><option value=\"+09:00\"></option>\
         <option value=\"UTC\"></option><option value=\"Asia/Seoul\"></option>\
         <option value=\"Asia/Shanghai\"></option><option value=\"Europe/London\"></option>\
         <option value=\"Europe/Paris\"></option><option value=\"America/New_York\"></option>\
         <option value=\"America/Los_Angeles\"></option></datalist></label> \
         <button type=\"submit\">{}</button></p>\
         <p><small>{}</small></p></form>\
         <h2>{}</h2>\
         <form method=\"post\" action=\"/settings/password\" class=\"vform\">{}\
         <p><label>{}<br><input type=\"password\" name=\"current_password\" required></label></p>\
         <p><label>{}<br><input type=\"password\" name=\"new_password\" required></label></p>\
         <p><label>{}<br><input type=\"password\" name=\"confirm_password\" required></label></p>\
         <p><button type=\"submit\">{}</button></p></form>\
         <h2>{}</h2>\
         <p>{} <a href=\"/settings/totp\">{}</a></p>\
         <h2>{}</h2>\
         <form method=\"post\" action=\"/settings/notifications\" class=\"vform\">{}\
         <p><label>{}<br><input type=\"email\" name=\"notify_email\" value=\"{}\"></label></p>\
         <p><label><input type=\"checkbox\" name=\"mail_enabled\" value=\"1\"{}> {}</label></p>\
         <p><small>{}</small></p>\
         <p><button type=\"submit\">{}</button></p></form>\
         <p><a href=\"/settings/tokens\">{}</a> · <a href=\"/settings/keys\">{}</a> · \
         <a href=\"/settings/replies\">{}</a></p>",
        crumbs,
        i18n::t(lang, "settings.title"),
        csrf_field(&csrf),
        i18n::t(lang, "settings.language"),
        ja_sel,
        i18n::t(lang, "settings.language.ja"),
        en_sel,
        i18n::t(lang, "settings.save"),
        csrf_field(&csrf),
        i18n::t(lang, "settings.timezone"),
        esc(&tz_spec),
        i18n::t(lang, "settings.save"),
        i18n::tf(
            lang,
            "settings.timezone.note",
            &[("site", &tz_site_label)]
        ),
        i18n::t(lang, "settings.password.title"),
        csrf_field(&csrf),
        i18n::t(lang, "settings.password.current"),
        i18n::t(lang, "settings.password.new"),
        i18n::t(lang, "settings.password.confirm"),
        i18n::t(lang, "settings.password.submit"),
        i18n::t(lang, "totp.title"),
        i18n::t(
            lang,
            if totp_on {
                "totp.status.on"
            } else {
                "totp.status.off"
            }
        ),
        i18n::t(lang, "totp.settings_link"),
        i18n::t(lang, "settings.notify.title"),
        csrf_field(&csrf),
        i18n::t(lang, "settings.notify.email"),
        esc(&prefs.email),
        mail_checked,
        i18n::t(lang, "settings.notify.enabled"),
        i18n::t(lang, "settings.notify.note"),
        i18n::t(lang, "settings.save"),
        i18n::t(lang, "nav.tokens"),
        i18n::t(lang, "nav.keys"),
        i18n::t(lang, "settings.replies")
    );
    let title = i18n::t(lang, "settings.title");
    page(&title, Some(&user), &csrf, &body)
}

pub async fn set_language_submit(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let locale = field(&form, "locale");
    if locale != "ja" && locale != "en" {
        return forbidden();
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_user_locale(&conn, user.id, &locale);
    }
    redirect("/settings")
}

pub async fn set_timezone_submit(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let raw = field(&form, "timezone");
    let spec = raw.trim();
    // An empty value clears the override (back to the site
    // default). A non-empty value must parse as a zone name or a
    // fixed offset; anything else is shown as an error on the
    // settings page instead of being stored.
    if !spec.is_empty() && crate::tz::parse(spec).is_none() {
        let lang = &user.locale;
        let csrf = futsunushi::csrf_token(&req.headers);
        let errors = vec![FormError::field(
            "timezone",
            i18n::t(lang, "settings.timezone.error"),
        )];
        let body = format!(
            "{}<h1>{}</h1>{}<p><a href=\"/settings\">{}</a></p>",
            root_crumbs(
                lang,
                vec![(i18n::t(lang, "settings.title"), "/settings".to_string())],
            ),
            i18n::t(lang, "settings.title"),
            error_summary(lang, &errors),
            i18n::t(lang, "settings.title")
        );
        let title = i18n::t(lang, "settings.title");
        return page(&title, Some(&user), &csrf, &body);
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_user_timezone(&conn, user.id, if spec.is_empty() { None } else { Some(spec) });
    }
    redirect("/settings")
}

// ---------- password change ----------

/// Render the settings page with an error note (used by the password
/// change flow, which lives on the settings page).
fn settings_error_page(user: &User, csrf: &str, msg_key: &str) -> Response {
    // Re-render via settings_page is not possible (it needs the raw
    // request), so show a minimal page with the message and a link
    // back; the language form stays one click away.
    let lang = &user.locale;
    // Every field on this form is a password, so nothing is kept;
    // the message still goes through the shared error summary
    // for the password form.
    let errors = vec![FormError::global(i18n::t(lang, msg_key))];
    let body = format!(
        "{}<h1>{}</h1>{}<p><a href=\"/settings\">{}</a></p>",
        root_crumbs(
            lang,
            vec![(i18n::t(lang, "settings.title"), "/settings".to_string())],
        ),
        i18n::t(lang, "settings.title"),
        error_summary(lang, &errors),
        i18n::t(lang, "settings.title")
    );
    let title = i18n::t(lang, "settings.title");
    page(&title, Some(user), csrf, &body)
}

pub async fn change_password(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let csrf = futsunushi::csrf_token(&req.headers);
    let current = field(&form, "current_password");
    let new_pw = field(&form, "new_password");
    let confirm = field(&form, "confirm_password");
    // The stored hash comes from the database row, not from the
    // session snapshot, so a change made elsewhere is respected.
    let stored_hash = {
        let conn = state.db.lock().unwrap();
        db::user_by_id(&conn, user.id)
            .ok()
            .flatten()
            .map(|u| u.password_hash)
            .unwrap_or_default()
    };
    if !futsunushi::verify_password(&current, &stored_hash) {
        return settings_error_page(&user, &csrf, "settings.password.error.current");
    }
    if new_pw.chars().count() < 8 {
        return settings_error_page(&user, &csrf, "settings.password.error.short");
    }
    if new_pw != confirm {
        return settings_error_page(&user, &csrf, "settings.password.error.mismatch");
    }
    let hash = match futsunushi::hash_password(&new_pw) {
        Ok(h) => h,
        Err(_) => return Response::text(500, "hash failed"),
    };
    let keep_hash = futsunushi::cookie_value(&req.headers, futsunushi::SESSION_COOKIE)
        .map(|raw| futsunushi::sha256_hex(&raw))
        .unwrap_or_default();
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_user_password(&conn, user.id, &hash);
        // Sign out every other session; this browser stays signed in.
        let _ = db::delete_user_sessions_except(&conn, user.id, &keep_hash);
    }
    redirect("/settings")
}

// ---------- forced password change ----------
//
// Accounts flagged in user_password_flags (created while the
// site setting `force_password_change` was on) land here at web
// login and cannot reach other web pages until they set a new
// password — the gate middleware in main.rs redirects them. Only
// the web surface is gated: API tokens, git Basic auth and SSH
// keep working with the initial password, so a migrated service
// or AI account is never locked out of its programmatic access.

fn password_required_form(user: &User, csrf: &str, error: Option<&str>) -> Response {
    let lang = &user.locale;
    let err = match error {
        Some(msg) => format!(
            "{}",
            error_summary(lang, &[FormError::global(msg.to_string())])
        ),
        None => String::new(),
    };
    let body = format!(
        "<div class=\"auth-card\"><h1>{}</h1><p>{}</p>{}\
         <form method=\"post\" action=\"/settings/password-required\" class=\"vform\">{}\
         <p><label>{}<br><input type=\"password\" name=\"current_password\" required></label></p>\
         <p><label>{}<br><input type=\"password\" name=\"new_password\" required></label></p>\
         <p><label>{}<br><input type=\"password\" name=\"confirm_password\" required></label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form></div>",
        i18n::t(lang, "password_required.title"),
        i18n::t(lang, "password_required.note"),
        err,
        csrf_field(csrf),
        i18n::t(lang, "settings.password.current"),
        i18n::t(lang, "settings.password.new"),
        i18n::t(lang, "settings.password.confirm"),
        i18n::t(lang, "settings.password.submit")
    );
    let title = i18n::t(lang, "password_required.title");
    page(&title, Some(user), csrf, &body)
}

pub async fn password_required_page(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let required = {
        let conn = state.db.lock().unwrap();
        db::password_change_required(&conn, user.id).unwrap_or(false)
    };
    if !required {
        return redirect("/settings");
    }
    let csrf = futsunushi::csrf_token(&req.headers);
    password_required_form(&user, &csrf, None)
}

pub async fn password_required_submit(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = user.locale.clone();
    let err = |key: &str| {
        let msg = i18n::t(&lang, key);
        password_required_form(&user, &csrf, Some(&msg))
    };
    let current = field(&form, "current_password");
    let new_pw = field(&form, "new_password");
    let confirm = field(&form, "confirm_password");
    let stored_hash = {
        let conn = state.db.lock().unwrap();
        db::user_by_id(&conn, user.id)
            .ok()
            .flatten()
            .map(|u| u.password_hash)
            .unwrap_or_default()
    };
    if !futsunushi::verify_password(&current, &stored_hash) {
        return err("settings.password.error.current");
    }
    if new_pw.chars().count() < 8 {
        return err("settings.password.error.short");
    }
    if new_pw != confirm {
        return err("settings.password.error.mismatch");
    }
    let hash = match futsunushi::hash_password(&new_pw) {
        Ok(h) => h,
        Err(_) => return Response::text(500, "hash failed"),
    };
    let keep_hash = futsunushi::cookie_value(&req.headers, futsunushi::SESSION_COOKIE)
        .map(|raw| futsunushi::sha256_hex(&raw))
        .unwrap_or_default();
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_user_password(&conn, user.id, &hash);
        let _ = db::set_password_change_required(&conn, user.id, false);
        let _ = db::delete_user_sessions_except(&conn, user.id, &keep_hash);
    }
    redirect("/")
}

// ---------- SSH keys ----------

pub async fn keys_page(state: AppState, req: Request) -> Response {
    keys_page_inner(&state, &req, &[], "", "")
}

fn keys_page_inner(
    state: &AppState,
    req: &Request,
    errors: &[FormError],
    name_value: &str,
    key_value: &str,
) -> Response {
    let user = match require_user(state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let keys = {
        let conn = state.db.lock().unwrap();
        db::list_ssh_keys(&conn, user.id).unwrap_or_default()
    };
    let lang = &user.locale;
    let mut rows = String::new();
    for k in &keys {
        let fp = crate::ssh::key_fingerprint(&k.public_key).unwrap_or_default();
        rows.push_str(&format!(
            "<tr><td>{}</td><td><code>{}</code></td><td>{}</td>\
             <td><form method=\"post\" action=\"/settings/keys/delete\">{}\
             <input type=\"hidden\" name=\"id\" value=\"{}\"><button type=\"submit\">{}</button></form></td></tr>",
            esc(&k.name),
            esc(&fp),
            fmt_ts(k.created_at),
            csrf_field(&csrf),
            k.id,
            i18n::t(lang, "keys.delete")
        ));
    }
    let crumbs = root_crumbs(
        lang,
        vec![
            (i18n::t(lang, "settings.title"), "/settings".to_string()),
            (i18n::t(lang, "keys.title"), "/settings/keys".to_string()),
        ],
    );
    let body = format!(
        "{}<h1>{}</h1><p>{}</p>{}<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{}</table></div>\
         <h2>{}</h2><form method=\"post\" action=\"/settings/keys\" class=\"vform\">{}\
         <p><label>{}<br><input id=\"field-name\" name=\"name\" required value=\"{}\"></label>{}</p>\
         <p><label>{}<br><textarea id=\"field-public_key\" name=\"public_key\" rows=\"3\" cols=\"70\" required>{}</textarea></label>{}</p>\
         <p><button type=\"submit\">{}</button></p></form>",
        crumbs,
        i18n::t(lang, "keys.title"),
        i18n::t(lang, "keys.note"),
        error_summary(lang, errors),
        i18n::t(lang, "dashboard.col.name"),
        i18n::t(lang, "keys.col.fingerprint"),
        i18n::t(lang, "tokens.col.created"),
        rows,
        i18n::t(lang, "keys.new"),
        csrf_field(&csrf),
        i18n::t(lang, "dashboard.col.name"),
        esc(name_value),
        field_error(errors, "name"),
        i18n::t(lang, "keys.public_key"),
        esc(key_value),
        field_error(errors, "public_key"),
        i18n::t(lang, "keys.add")
    );
    let title = i18n::t(lang, "keys.title");
    page(&title, Some(&user), &csrf, &body)
}

pub async fn create_key(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let name_raw = field(&form, "name");
    let name = name_raw.trim();
    let raw_key = field(&form, "public_key");
    // Collect both problems at once and re-render with the input
    // kept.
    let mut errors: Vec<FormError> = Vec::new();
    if name.is_empty() {
        errors.push(FormError::field(
            "name",
            i18n::t(&user.locale, "keys.error.name_required"),
        ));
    }
    let normalized = crate::ssh::parse_public_key(raw_key.trim());
    if normalized.is_none() {
        errors.push(FormError::field(
            "public_key",
            i18n::t(&user.locale, "keys.error.invalid"),
        ));
    }
    if !errors.is_empty() {
        return keys_page_inner(&state, &req, &errors, &name_raw, &raw_key);
    }
    let normalized = normalized.expect("the key parsed when there are no errors");
    let created = {
        let conn = state.db.lock().unwrap();
        db::create_ssh_key(&conn, user.id, name, &normalized)
    };
    match created {
        Ok(_) => redirect("/settings/keys"),
        Err(_) => {
            let errors = vec![FormError::global(i18n::t(
                &user.locale,
                "keys.error.duplicate",
            ))];
            keys_page_inner(&state, &req, &errors, &name_raw, &raw_key)
        }
    }
}

pub async fn delete_key(state: AppState, req: Request) -> Response {
    let user = match require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let id: i64 = field(&form, "id").parse().unwrap_or(0);
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_ssh_key(&conn, user.id, id);
    }
    redirect("/settings/keys")
}

// ---------- repository deletion ----------

pub async fn repo_delete_page(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or_default();
    let name = req.param("repo").unwrap_or_default();
    let ctx = match load_repo(&state, &req, key, name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if ctx.role != "admin" {
        return forbidden();
    }
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &ctx.user.locale;
    let crumbs = repo_crumbs(
        &ctx,
        vec![(
            i18n::t(lang, "repo.delete.title"),
            format!("/{}/{}/delete", ctx.project.key, ctx.repo.name),
        )],
    );
    let tree_action = format!(
        "/{}/{}/tree",
        esc(&ctx.project.key),
        esc(&ctx.repo.name)
    );
    let sidebar = project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
    let clones = clone_urls(&state, &req, key, name);
    // History rescan section: sits above the danger zone on
    // this admin-only page; the submit handler is
    // `repo_rescan_refs_submit`.
    let rescan_section = format!(
        "<section><h2>{}</h2><p>{}</p>\
         <form method=\"post\" action=\"/{}/{}/rescan-refs\">{}\
         <p><label><input type=\"checkbox\" name=\"apply_effects\"> {}</label></p>\
         <p><button type=\"submit\">{}</button></p></form></section>",
        i18n::t(lang, "repo.rescan.title"),
        i18n::t(lang, "repo.rescan.note"),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        csrf_field(&csrf),
        i18n::t(lang, "repo.rescan.apply_effects"),
        i18n::t(lang, "repo.rescan.submit")
    );
    let body = format!(
        "{}{}{}<div class=\"danger-zone\"><h2>{}</h2><p>{}</p>\
         <form method=\"post\" action=\"/{}/{}/delete\">{}\
         <p><label>{}<br><input name=\"confirm_name\" required></label></p>\
         <p><button type=\"submit\" class=\"btn-danger\">{}</button></p></form></div>",
        crumbs,
        repo_header(
            &ctx,
            &ctx.repo.default_branch,
            &tree_action,
            None,
            "delete",
            &clones
        ),
        rescan_section,
        i18n::t(lang, "repo.delete.title"),
        i18n::tf(lang, "repo.delete.warning", &[("name", &ctx.repo.name)]),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        csrf_field(&csrf),
        i18n::tf(lang, "repo.delete.confirm_label", &[("name", &ctx.repo.name)]),
        i18n::t(lang, "repo.delete.submit")
    );
    let title = i18n::t(lang, "repo.delete.title");
    page_project(&title, Some(&ctx.user), &csrf, &body, sidebar)
}

pub async fn repo_delete_submit(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or_default().to_string();
    let name = req.param("repo").unwrap_or_default().to_string();
    let ctx = match load_repo(&state, &req, &key, &name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if ctx.role != "admin" {
        return forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    // Two-step confirmation: the admin must type the repository name.
    if field(&form, "confirm_name") != ctx.repo.name {
        return repo_delete_page(state, req).await;
    }
    {
        // Release asset files live outside the git directory;
        // remove them first (the rows go with delete_repository).
        let release_ids: Vec<i64> = {
            let conn = state.db.lock().unwrap();
            db::list_releases(&conn, ctx.repo.id)
                .unwrap_or_default()
                .iter()
                .map(|r| r.id)
                .collect()
        };
        for rid in release_ids {
            let dir = state
                .config
                .data_dir
                .join("release_assets")
                .join(rid.to_string());
            let _ = std::fs::remove_dir_all(dir);
        }
        let conn = state.db.lock().unwrap();
        if db::delete_repository(&conn, ctx.repo.id).is_err() {
            return Response::text(500, "delete failed");
        }
    }
    let _ = std::fs::remove_dir_all(&ctx.disk);
    redirect(&format!("/{key}"))
}

/// Projects the user may fork INTO: those where they hold a
/// writer role (admin/developer) — the fork lands under the
/// destination project's rules, per the fork spec.
fn fork_dest_projects(state: &AppState, user: &User) -> Vec<Project> {
    let conn = state.db.lock().unwrap();
    db::projects_for_user(&conn, user.id, user.is_admin)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            matches!(
                db::member_role(&conn, p.id, user)
                    .ok()
                    .flatten()
                    .as_deref(),
                Some("admin") | Some("developer")
            )
        })
        .collect()
}

/// Shared page frame for the fork / forks / sync pages.
fn fork_page(
    state: &AppState,
    req: &Request,
    ctx: &RepoCtx,
    title_key: &str,
    tail_label: String,
    tail_path: String,
    section: String,
) -> Response {
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &ctx.user.locale;
    let crumbs = repo_crumbs(ctx, vec![(tail_label, tail_path)]);
    let tree_action = format!(
        "/{}/{}/tree",
        esc(&ctx.project.key),
        esc(&ctx.repo.name)
    );
    let sidebar = project_sidebar(state, lang, &ctx.project, &ctx.role, "repos");
    let clones = clone_urls(state, req, &ctx.project.key, &ctx.repo.name);
    let body = format!(
        "{}{}{}",
        crumbs,
        repo_header(
            ctx,
            &ctx.repo.default_branch,
            &tree_action,
            None,
            "tree",
            &clones,
        ),
        section
    );
    let title = i18n::t(lang, title_key);
    page_project(&title, Some(&ctx.user), &csrf, &body, sidebar)
}

fn fork_form_section(
    ctx: &RepoCtx,
    csrf: &str,
    dests: &[Project],
    error: Option<&str>,
) -> String {
    let lang = &ctx.user.locale;
    let mut out = format!(
        "<section><h2>{}</h2><p>{}</p>",
        esc(&i18n::t(lang, "repo.fork.title")),
        esc(&i18n::t(lang, "repo.fork.note")),
    );
    if let Some(e) = error {
        out.push_str(&format!("<p class=\"error\">{}</p>", esc(e)));
    }
    if dests.is_empty() {
        out.push_str(&format!(
            "<p>{}</p></section>",
            esc(&i18n::t(lang, "repo.fork.none"))
        ));
        return out;
    }
    let mut opts = String::new();
    for p in dests {
        let sel = if p.id == ctx.project.id { " selected" } else { "" };
        opts.push_str(&format!(
            "<option value=\"{}\"{}>{} ({})</option>",
            p.id,
            sel,
            esc(&p.name),
            esc(&p.key),
        ));
    }
    out.push_str(&format!(
        "<form method=\"post\" action=\"/{}/{}/fork\" class=\"vform\">{}\
         <p><label>{} <select name=\"dest_project_id\">{}</select></label></p>\
         <p><label>{} <input name=\"name\" value=\"{}\" required></label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form></section>",
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        csrf_field(csrf),
        esc(&i18n::t(lang, "repo.fork.dest_project")),
        opts,
        esc(&i18n::t(lang, "repo.fork.name")),
        esc(&ctx.repo.name),
        esc(&i18n::t(lang, "repo.fork.submit")),
    ));
    out
}

pub async fn repo_fork_page(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or_default().to_string();
    let name = req.param("repo").unwrap_or_default().to_string();
    let ctx = match load_repo(&state, &req, &key, &name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let dests = fork_dest_projects(&state, &ctx.user);
    let section = fork_form_section(&ctx, &csrf, &dests, None);
    fork_page(
        &state,
        &req,
        &ctx,
        "repo.fork.title",
        i18n::t(&ctx.user.locale, "repo.fork"),
        format!("/{}/{}/fork", ctx.project.key, ctx.repo.name),
        section,
    )
}

pub async fn repo_fork_submit(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or_default().to_string();
    let name = req.param("repo").unwrap_or_default().to_string();
    let ctx = match load_repo(&state, &req, &key, &name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let lang = ctx.user.locale.clone();
    let csrf = futsunushi::csrf_token(&req.headers);
    let dests = fork_dest_projects(&state, &ctx.user);
    let dest_id: i64 = field(&form, "dest_project_id").parse().unwrap_or(0);
    let new_name = field(&form, "name").trim().to_string();
    let fail = |ctx: &RepoCtx, msg: String| {
        let section = fork_form_section(ctx, &csrf, &dests, Some(&msg));
        fork_page(
            &state,
            &req,
            ctx,
            "repo.fork.title",
            i18n::t(&lang, "repo.fork"),
            format!("/{}/{}/fork", ctx.project.key, ctx.repo.name),
            section,
        )
    };
    let dest = match dests.iter().find(|p| p.id == dest_id) {
        Some(p) => p.clone(),
        None => return fail(&ctx, i18n::t(&lang, "repo.fork.none")),
    };
    if !futsunushi::valid_slug(&new_name) {
        return fail(
            &ctx,
            i18n::t(&lang, "repo.fork.error.name_taken"),
        );
    }
    // Name collision in the destination project: stop, never
    // overwrite (the fork spec).
    let taken = {
        let conn = state.db.lock().unwrap();
        db::repo_by_name(&conn, dest.id, &new_name)
            .ok()
            .flatten()
            .is_some()
    };
    let dest_rel = format!("{}/{}.git", dest.key, new_name);
    let dest_abs = state.config.repos_dir.join(&dest_rel);
    if taken || dest_abs.exists() {
        return fail(
            &ctx,
            i18n::t(&lang, "repo.fork.error.name_taken"),
        );
    }
    // Server-side copy. A local `git clone --bare` hardlinks the
    // object store, so forking a large repository is cheap; the
    // clone's `origin` remote (pointing back at the source path)
    // is removed — the fork relation lives in the database, not
    // in git config.
    let src_abs = ctx.disk.clone();
    let clone_out = std::process::Command::new("git")
        .arg("clone")
        .arg("--bare")
        .arg("--quiet")
        .arg(&src_abs)
        .arg(&dest_abs)
        .output();
    match clone_out {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            eprintln!(
                "okuninushi: fork clone {} -> {} failed: {}",
                src_abs.display(),
                dest_abs.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
            let _ = std::fs::remove_dir_all(&dest_abs);
            return Response::text(
                500,
                &i18n::t(&lang, "repo.create_failed"),
            );
        }
        Err(e) => {
            eprintln!("okuninushi: fork clone could not start: {e}");
            return Response::text(
                500,
                &i18n::t(&lang, "repo.create_failed"),
            );
        }
    }
    let _ = std::process::Command::new("git")
        .arg("-C")
        .arg(&dest_abs)
        .arg("remote")
        .arg("remove")
        .arg("origin")
        .output();
    let created = {
        let conn = state.db.lock().unwrap();
        db::create_repository(
            &conn,
            dest.id,
            &new_name,
            &dest_rel,
            &ctx.repo.default_branch,
        )
        .and_then(|id| db::record_fork(&conn, id, ctx.repo.id, ctx.user.id).map(|_| id))
    };
    match created {
        Ok(_) => redirect(&format!("/{}/{}", dest.key, new_name)),
        Err(e) => {
            eprintln!("okuninushi: fork record failed: {e}");
            let _ = std::fs::remove_dir_all(&dest_abs);
            Response::text(500, &i18n::t(&lang, "repo.create_failed"))
        }
    }
}

pub async fn repo_forks_page(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or_default().to_string();
    let name = req.param("repo").unwrap_or_default().to_string();
    let ctx = match load_repo(&state, &req, &key, &name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let forks = {
        let conn = state.db.lock().unwrap();
        db::forks_of(&conn, ctx.repo.id)
            .unwrap_or_default()
            .into_iter()
            .map(|f| {
                let project = db::project_by_id(&conn, f.project_id)
                    .ok()
                    .flatten();
                let count = db::forks_of(&conn, f.id).map(|v| v.len()).unwrap_or(0);
                (f, project, count)
            })
            .collect::<Vec<_>>()
    };
    let mut section = format!(
        "<section><h2>{}</h2>",
        esc(&i18n::t(lang, "repo.forks"))
    );
    if forks.is_empty() {
        section.push_str(&format!(
            "<p>{}</p></section>",
            esc(&i18n::t(lang, "repo.forks.empty"))
        ));
    } else {
        section.push_str("<table><tbody>");
        for (f, project, count) in &forks {
            let Some(p) = project else { continue };
            section.push_str(&format!(
                "<tr><td><a href=\"/{}/{}\">{} / {}</a></td><td>{}</td></tr>",
                esc(&p.key),
                esc(&f.name),
                esc(&p.key),
                esc(&f.name),
                esc(&i18n::tf(
                    lang,
                    "repo.forks.count",
                    &[("count", &count.to_string())],
                )),
            ));
        }
        section.push_str("</tbody></table></section>");
    }
    fork_page(
        &state,
        &req,
        &ctx,
        "repo.forks",
        i18n::t(lang, "repo.forks"),
        format!("/{}/{}/forks", ctx.project.key, ctx.repo.name),
        section,
    )
}

pub async fn repo_sync_page(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or_default().to_string();
    let name = req.param("repo").unwrap_or_default().to_string();
    let ctx = match load_repo(&state, &req, &key, &name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if ctx.role != "admin" && ctx.role != "developer" {
        return forbidden();
    }
    let lang = &ctx.user.locale;
    let csrf = futsunushi::csrf_token(&req.headers);
    let section = match &ctx.fork_source {
        None => format!(
            "<section><h2>{}</h2><p>{}</p></section>",
            esc(&i18n::t(lang, "repo.sync.title")),
            esc(&i18n::t(lang, "repo.sync.not_fork")),
        ),
        Some((src_key, src_name)) => format!(
            "<section><h2>{}</h2><p>{}</p>\
             <p>{} <a href=\"/{}/{}\">{}/{}</a></p>\
             <form method=\"post\" action=\"/{}/{}/sync-upstream\">{}\
             <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form></section>",
            esc(&i18n::t(lang, "repo.sync.title")),
            esc(&i18n::t(lang, "repo.sync.note")),
            esc(&i18n::t(lang, "repo.forked_from")),
            esc(src_key),
            esc(src_name),
            esc(src_key),
            esc(src_name),
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            csrf_field(&csrf),
            esc(&i18n::t(lang, "repo.sync.submit")),
        ),
    };
    fork_page(
        &state,
        &req,
        &ctx,
        "repo.sync.title",
        i18n::t(lang, "repo.sync"),
        format!("/{}/{}/sync", ctx.project.key, ctx.repo.name),
        section,
    )
}

/// Sync fork (GitHub's "Sync fork"): bring the upstream default
/// branch into this fork's default branch — fast-forward when
/// the fork is merely behind, a merge commit when it diverged,
/// and no change at all on conflict.
pub async fn repo_sync_submit(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or_default().to_string();
    let name = req.param("repo").unwrap_or_default().to_string();
    let ctx = match load_repo(&state, &req, &key, &name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if ctx.role != "admin" && ctx.role != "developer" {
        return forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let lang = ctx.user.locale.clone();
    let result_section = |msg: String| {
        format!(
            "<section><h2>{}</h2><p>{}</p>\
             <p><a href=\"/{}/{}\">{} / {}</a></p></section>",
            esc(&i18n::t(&lang, "repo.sync.title")),
            esc(&msg),
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
        )
    };
    let reply = |msg: String| {
        fork_page(
            &state,
            &req,
            &ctx,
            "repo.sync.title",
            i18n::t(&lang, "repo.sync"),
            format!("/{}/{}/sync", ctx.project.key, ctx.repo.name),
            result_section(msg),
        )
    };
    let source = {
        let conn = state.db.lock().unwrap();
        db::fork_source(&conn, ctx.repo.id).ok().flatten()
    };
    let Some(source) = source else {
        return reply(i18n::t(&lang, "repo.sync.not_fork"));
    };
    let src_disk = state.config.repos_dir.join(&source.disk_path);
    let src_key = {
        let conn = state.db.lock().unwrap();
        db::project_by_id(&conn, source.project_id)
            .ok()
            .flatten()
            .map(|p| p.key)
            .unwrap_or_default()
    };
    let tmp_ref = "refs/sync-upstream";
    if !git_ops::fetch_ref(
        &ctx.disk,
        &src_disk,
        &format!("refs/heads/{}", source.default_branch),
        tmp_ref,
    ) {
        return reply(i18n::t(&lang, "repo.sync.done_uptodate"));
    }
    let up_tip = git_ops::ref_tip(&ctx.disk, tmp_ref);
    let fork_tip = git_ops::branch_tip(&ctx.disk, &ctx.repo.default_branch);
    let finish = |msg: String| {
        let _ = git_ops::delete_ref(&ctx.disk, tmp_ref);
        reply(msg)
    };
    let Some(up_tip) = up_tip else {
        return finish(i18n::t(&lang, "repo.sync.done_uptodate"));
    };
    if fork_tip.as_deref() == Some(up_tip.as_str()) {
        return finish(i18n::t(&lang, "repo.sync.done_uptodate"));
    }
    let dst_ref = format!("refs/heads/{}", ctx.repo.default_branch);
    let zero = "0000000000000000000000000000000000000000";
    // The fork already contains the upstream tip (it is ahead):
    // nothing to take in.
    if let Some(ft) = &fork_tip {
        if git_ops::merge_base(&ctx.disk, ft, &up_tip).as_deref()
            == Some(up_tip.as_str())
        {
            return finish(i18n::t(&lang, "repo.sync.done_uptodate"));
        }
    }
    let behind = match &fork_tip {
        None => true,
        Some(ft) => {
            git_ops::merge_base(&ctx.disk, ft, &up_tip).as_deref()
                == Some(ft.as_str())
        }
    };
    if behind {
        let old = fork_tip.as_deref().unwrap_or(zero);
        return match git_ops::update_ref(&ctx.disk, &dst_ref, &up_tip, old) {
            Ok(()) => finish(i18n::t(&lang, "repo.sync.done_ff")),
            Err(_) => finish(i18n::t(&lang, "repo.sync.conflict")),
        };
    }
    let fork_tip = fork_tip.unwrap_or_default();
    let tree = match git_ops::merge_tree(&ctx.disk, &fork_tip, &up_tip) {
        Ok(git_ops::MergeTree::Clean(t)) => t,
        _ => return finish(i18n::t(&lang, "repo.sync.conflict")),
    };
    let author = if ctx.user.display_name.trim().is_empty() {
        ctx.user.login.clone()
    } else {
        ctx.user.display_name.clone()
    };
    let email = format!("{}@okuninushi.local", ctx.user.login);
    let message = format!(
        "Sync upstream {}/{} into {}\n",
        src_key, source.name, ctx.repo.default_branch
    );
    let merged = git_ops::commit_tree(
        &ctx.disk,
        &tree,
        &[fork_tip.clone(), up_tip],
        &message,
        &author,
        &email,
    )
    .and_then(|new_commit| {
        git_ops::update_ref(&ctx.disk, &dst_ref, &new_commit, &fork_tip)
    });
    match merged {
        Ok(()) => finish(i18n::t(&lang, "repo.sync.done_merged")),
        Err(_) => finish(i18n::t(&lang, "repo.sync.conflict")),
    }
}

/// History rescan: re-scan every commit reachable from the
/// repository's ref tips and link them to issues, from the button
/// on the repository management page (`repo_delete_page`, project
/// admins only — this handler re-checks). The actor is the user
/// who clicked; notifications go through the normal server path
/// (state is passed to the shared scan). Without the
/// `apply_effects` checkbox only links are created; with it,
/// closing transitions and `@time` entries are applied as well
/// (time entries only for newly created links — a rescan never
/// double-records time). The result page shows the counts.
pub async fn repo_rescan_refs_submit(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or_default().to_string();
    let name = req.param("repo").unwrap_or_default().to_string();
    let ctx = match load_repo(&state, &req, &key, &name) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if ctx.role != "admin" {
        return forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return forbidden();
    }
    let apply_effects = form.contains_key("apply_effects");
    let inclusions: Vec<String> = git_ops::ref_tips(&ctx.disk)
        .into_iter()
        .map(|(_, sha)| sha)
        .collect();
    let commits = git_ops::log_commits_detailed_all(&ctx.disk, &inclusions, &[]);
    let report = {
        let conn = state.db.lock().unwrap();
        crate::git_http::link_scanned_commits(
            &conn,
            Some(&state),
            ctx.project.id,
            ctx.repo.id,
            &ctx.user,
            &commits,
            apply_effects,
        )
    };
    // Result page: same composition as the management page
    // (crumbs + repo header + project sidebar), counts + back link.
    let csrf = futsunushi::csrf_token(&req.headers);
    let lang = &ctx.user.locale;
    let crumbs = repo_crumbs(
        &ctx,
        vec![(
            i18n::t(lang, "repo.rescan.title"),
            format!("/{}/{}/delete", ctx.project.key, ctx.repo.name),
        )],
    );
    let tree_action = format!(
        "/{}/{}/tree",
        esc(&ctx.project.key),
        esc(&ctx.repo.name)
    );
    let sidebar = project_sidebar(&state, &ctx.user.locale, &ctx.project, &ctx.role, "repos");
    let clones = clone_urls(&state, &req, &key, &name);
    let count_line = |key: &str, n: usize| {
        let n = n.to_string();
        format!("<li>{}</li>", esc(&i18n::tf(lang, key, &[("count", &n)])))
    };
    let body = format!(
        "{}{}<section><h2>{}</h2><ul>{}{}{}{}{}{}</ul><p>{}</p>\
         <p><a href=\"/{}/{}/delete\">{}</a></p></section>",
        crumbs,
        repo_header(
            &ctx,
            &ctx.repo.default_branch,
            &tree_action,
            None,
            "delete",
            &clones
        ),
        i18n::t(lang, "repo.rescan.title"),
        count_line("repo.rescan.result.scanned", report.scanned_commits),
        count_line("repo.rescan.result.links", report.links_added),
        count_line(
            "repo.rescan.result.transitions_applied",
            report.transitions_applied
        ),
        count_line(
            "repo.rescan.result.transitions_skipped",
            report.transitions_skipped
        ),
        count_line(
            "repo.rescan.result.time_recorded",
            report.time_entries_recorded
        ),
        count_line("repo.rescan.result.time_skipped", report.time_entries_skipped),
        i18n::t(lang, "repo.rescan.note"),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        i18n::t(lang, "repo.rescan.back")
    );
    let title = i18n::t(lang, "repo.rescan.title");
    page_project(&title, Some(&ctx.user), &csrf, &body, sidebar)
}

#[cfg(test)]
mod tests {
    use super::{rewrite_readme_links, strip_code_regions, text_mentions_login};

    #[test]
    fn readme_relative_link_goes_to_blob() {
        let out = rewrite_readme_links("[doc](docs/guide.md)", "demo", "repo", "main");
        assert_eq!(out, "[doc](/demo/repo/blob?ref=main&path=docs/guide.md)");
        // `./` is dropped and inner `.` / `..` are resolved
        // against the repository root.
        let out = rewrite_readme_links("[doc](./docs/../docs/guide.md)", "demo", "repo", "main");
        assert_eq!(out, "[doc](/demo/repo/blob?ref=main&path=docs/guide.md)");
    }

    #[test]
    fn readme_image_goes_to_raw() {
        let out = rewrite_readme_links("![pic](img/a.png)", "demo", "repo", "main");
        assert_eq!(out, "![pic](/demo/repo/raw?ref=main&path=img/a.png)");
    }

    #[test]
    fn readme_directory_link_goes_to_tree() {
        let out = rewrite_readme_links("[dir](docs/)", "demo", "repo", "main");
        assert_eq!(out, "[dir](/demo/repo/tree?ref=main&path=docs)");
    }

    #[test]
    fn readme_absolute_and_anchor_links_are_unchanged() {
        let src = "[a](https://example.com/x) [b](#section) [c](/abs/path) [d](mailto:a@example.com)";
        assert_eq!(rewrite_readme_links(src, "demo", "repo", "main"), src);
    }

    #[test]
    fn readme_root_escaping_dotdot_is_unchanged() {
        let src = "[x](../outside.md) ![y](../../a.png)";
        assert_eq!(rewrite_readme_links(src, "demo", "repo", "main"), src);
    }

    #[test]
    fn mentions_in_plain_text() {
        assert!(text_mentions_login("hello @mei please", "mei"));
        assert!(text_mentions_login("@mei", "mei"));
        assert!(!text_mentions_login("mail me at mei@example.com", "mei"));
        assert!(!text_mentions_login("hello @mei2", "mei"));
        assert!(!text_mentions_login("no mention here", "mei"));
    }

    #[test]
    fn mentions_in_code_do_not_count() {
        // Inline code.
        assert!(!text_mentions_login("run `@mei` now", "mei"));
        assert!(!text_mentions_login("`` @mei ``", "mei"));
        // Fenced block.
        assert!(!text_mentions_login("before\n```\n@mei\n```\nafter", "mei"));
        // Indented block (4 spaces and tab).
        assert!(!text_mentions_login("text\n\n    @mei\n", "mei"));
        assert!(!text_mentions_login("text\n\n\t@mei\n", "mei"));
        // A mention outside the code still counts.
        assert!(text_mentions_login("`code` and @mei", "mei"));
        assert!(text_mentions_login("```\ncode\n```\n@mei", "mei"));
        // An unclosed backtick is literal text, so the mention counts.
        assert!(text_mentions_login("a ` b @mei", "mei"));
    }

    #[test]
    fn strip_keeps_non_code_text() {
        let out = strip_code_regions("hello `x` world");
        assert!(out.contains("hello"));
        assert!(out.contains("world"));
        assert!(!out.contains('x'));
    }
}
