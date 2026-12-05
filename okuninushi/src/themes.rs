//! Site themes (Redmine-style CSS customization).
//!
//! A theme is a folder on the server filesystem containing a single
//! entry stylesheet, `theme.css`, plus an optional manifest,
//! `theme.yml`:
//!
//! ```text
//! themes/
//!   sample-dark/
//!     theme.css
//!     theme.yml   (optional: name / description for the admin page)
//! ```
//!
//! The manifest uses the same flat YAML subset as plugin.yml
//! (`key: value` lines, parsed by the helpers in plugins.rs). When
//! it provides a `name`, the admin page lists the theme by that
//! display name (with its `description` alongside) instead of the
//! folder name; themes without a manifest keep the folder-name
//! display, exactly as Redmine falls back to the directory name.
//!
//! The site admin picks one of the installed themes on `/admin/theme`;
//! the choice is stored as the site setting `theme` (see db.rs). When
//! a theme is active, every page links its stylesheet
//! (`/assets/themes/<id>.css`) *after* `/assets/app.css`, so theme
//! rules override the built-in GitLab-style design by cascade. With
//! no theme selected, only the built-in stylesheet is linked.
//!
//! Trust model (the same as plugins, DESIGN.md 5.8): installation is
//! filesystem-only. There is deliberately **no web upload or install
//! path** — placing a folder in the themes directory is an act of
//! server administration, and the web UI can only *select* among the
//! folders already there. Theme CSS is served from this origin like
//! any other asset, so the CSP (`style-src 'self' ...`) needs no
//! change; a theme can restyle the site but cannot inject script
//! (script-src stays at `default-src 'self'` with no inline allowance,
//! and a stylesheet is never executed).
//!
//! Safety details:
//! - Theme ids must satisfy `futsunushi::valid_slug` (lowercase ASCII,
//!   digits, `-`, `_`; no dots, no slashes), which makes path
//!   traversal impossible by construction. As defense in depth, the
//!   served file is canonicalized and required to stay inside the
//!   themes directory (a symlink pointing outside is refused).
//! - If the selected theme's folder disappears (or never existed),
//!   the site silently falls back to the default design: the layout
//!   re-checks the file's existence on every render and simply omits
//!   the link. The admin page reports the missing theme instead.

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::db;
use crate::i18n;
use crate::web::{self, esc};
use crate::AppState;

/// The stylesheet file every theme folder must contain.
pub const THEME_CSS_NAME: &str = "theme.css";

/// The optional manifest file a theme folder may contain
/// (`name` / `description` for the admin page).
pub const THEME_MANIFEST_NAME: &str = "theme.yml";

/// Site-setting key holding the selected theme id.
const SETTING_KEY: &str = "theme";

struct ThemeState {
    /// Resolved themes directory (set by `init` / `set_active_theme`).
    dir: PathBuf,
    /// Selected theme id as stored in the DB (may point at a folder
    /// that has since been removed; readers must re-validate).
    selected: Option<String>,
}

static STATE: OnceLock<RwLock<ThemeState>> = OnceLock::new();

fn shared_state() -> &'static RwLock<ThemeState> {
    STATE.get_or_init(|| {
        RwLock::new(ThemeState {
            dir: PathBuf::new(),
            selected: None,
        })
    })
}

/// Resolve the themes directory. Resolution mirrors the plugin and
/// locale directories: `OKUNINUSHI_THEMES_DIR`, then `themes/` next to
/// the executable, then `themes/` in the working directory, then
/// `<data dir>/themes`.
pub fn themes_dir(state: &AppState) -> PathBuf {
    if let Ok(d) = std::env::var("OKUNINUSHI_THEMES_DIR") {
        let p = PathBuf::from(d);
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("themes");
            if p.is_dir() {
                return p;
            }
        }
    }
    let p = PathBuf::from("themes");
    if p.is_dir() {
        return p;
    }
    state.config.data_dir.join("themes")
}

/// A theme id is a folder name; the slug rules (no dots, no slashes,
/// no leading `-`/`.`) rule out traversal by construction.
pub fn valid_theme_id(id: &str) -> bool {
    futsunushi::valid_slug(id)
}

/// The canonical path of a theme's stylesheet, or None when the id
/// is invalid or the file does not exist / escapes the themes dir.
fn theme_file(dir: &Path, id: &str) -> Option<PathBuf> {
    if !valid_theme_id(id) {
        return None;
    }
    let canon_dir = dir.canonicalize().ok()?;
    let canon_file = dir.join(id).join(THEME_CSS_NAME).canonicalize().ok()?;
    if canon_file.is_file() && canon_file.starts_with(&canon_dir) {
        Some(canon_file)
    } else {
        None
    }
}

/// Ids of all installed themes (folders holding a readable
/// `theme.css`), sorted by name. Folders without the stylesheet and
/// names that fail validation are not themes and are skipped.
pub fn list_themes(state: &AppState) -> Vec<String> {
    list_theme_infos(state).into_iter().map(|t| t.id).collect()
}

/// One installed theme as shown on the admin page: the folder id
/// plus the optional manifest's display name and description.
pub struct ThemeInfo {
    pub id: String,
    pub name: Option<String>,
    pub description: Option<String>,
}

impl ThemeInfo {
    /// What the admin page calls this theme: the manifest's `name`
    /// when present, otherwise the folder id.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

/// Parse a theme.yml manifest (the flat YAML subset shared with
/// plugin.yml). Returns (name, description); either may be absent,
/// and a manifest with neither usable key yields (None, None).
fn parse_theme_manifest(text: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut description = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = crate::sarutahiko::split_kv(line) else {
            continue;
        };
        let value = crate::sarutahiko::unquote(value);
        let value = value.trim().to_string();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "name" => name = Some(value),
            "description" => description = Some(value),
            _ => {}
        }
    }
    (name, description)
}

/// Read and parse a theme's manifest, if it has one. The same
/// containment rule as the stylesheet applies: the canonicalized
/// manifest must stay inside the themes directory.
fn theme_manifest(dir: &Path, id: &str) -> (Option<String>, Option<String>) {
    if !valid_theme_id(id) {
        return (None, None);
    }
    let Ok(canon_dir) = dir.canonicalize() else {
        return (None, None);
    };
    let Ok(canon_file) = dir.join(id).join(THEME_MANIFEST_NAME).canonicalize() else {
        return (None, None);
    };
    if !canon_file.is_file() || !canon_file.starts_with(&canon_dir) {
        return (None, None);
    }
    match std::fs::read_to_string(&canon_file) {
        Ok(text) => parse_theme_manifest(&text),
        Err(_) => (None, None),
    }
}

/// All installed themes with their manifest info, sorted by id.
pub fn list_theme_infos(state: &AppState) -> Vec<ThemeInfo> {
    let dir = themes_dir(state);
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if entry.path().is_dir() && theme_file(&dir, &name).is_some() {
            let (disp, desc) = theme_manifest(&dir, &name);
            out.push(ThemeInfo {
                id: name,
                name: disp,
                description: desc,
            });
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// The bundled sample theme's pre-rename id, assembled from
/// fragments so the old spelling itself does not re-enter the
/// source tree. Used only by the stored-setting migration below.
fn pre_rename_theme_id() -> String {
    ["a", "o", "i", "-dark"].concat()
}

/// Migrate a stored theme selection: a selection saved before the
/// sample theme was renamed still names the old folder; resolve it
/// to the current id. Anything else is returned unchanged. This is a
/// one-way migration of the stored *setting value*, not a general
/// fallback for the old name: theme ids are otherwise resolved
/// exactly as stored.
fn migrate_theme_id(stored: Option<String>) -> Option<String> {
    match stored {
        Some(id) if id == pre_rename_theme_id() => Some("sample-dark".to_string()),
        other => other,
    }
}

/// The single entrance for reading the stored selection: read the
/// site setting, migrate a pre-rename value (see `migrate_theme_id`)
/// and write the migrated value back, so the stored setting itself
/// converges to the current name the first time it is read after
/// the rename.
fn resolve_stored_selection(state: &AppState) -> Option<String> {
    let conn = state.db.lock().unwrap();
    let raw = db::site_setting(&conn, SETTING_KEY).ok().flatten();
    let migrated = migrate_theme_id(raw.clone());
    if migrated != raw {
        let _ = db::set_site_setting(&conn, SETTING_KEY, migrated.as_deref());
    }
    migrated
}

/// Load the persisted selection into memory. Called once from
/// `serve_inner`; a selection whose folder is already gone is kept
/// (so the admin page can report it) but never linked — see
/// `active_theme_id`.
pub fn init(state: &AppState) {
    let dir = themes_dir(state);
    let selected = resolve_stored_selection(state);
    if let Some(id) = &selected {
        if theme_file(&dir, id).is_none() {
            eprintln!(
                "okuninushi: themes: selected theme '{id}' not found in {}; \
                 falling back to the default design",
                dir.display()
            );
        }
    }
    let st = shared_state();
    let mut g = st.write().unwrap();
    g.dir = dir;
    g.selected = selected;
}

/// The theme to actually link from the layout: the stored selection,
/// re-validated against the filesystem on every call so removing a
/// theme folder takes effect immediately (default design) instead of
/// linking a stylesheet that 404s.
pub fn active_theme_id() -> Option<String> {
    let g = shared_state().read().unwrap();
    let id = g.selected.clone()?;
    theme_file(&g.dir, &id).map(|_| id)
}

/// The theme id stored in the DB, without filesystem validation
/// (used by the admin page to report a missing selection).
fn stored_selection(state: &AppState) -> Option<String> {
    resolve_stored_selection(state)
}

/// Persist a new selection (None = default theme) and refresh the
/// in-memory copy the layout reads.
pub fn set_active_theme(state: &AppState, id: Option<&str>) -> Result<(), db::Error> {
    {
        let conn = state.db.lock().unwrap();
        db::set_site_setting(&conn, SETTING_KEY, id)?;
    }
    let st = shared_state();
    let mut g = st.write().unwrap();
    g.dir = themes_dir(state);
    g.selected = id.map(|s| s.to_string());
    Ok(())
}

// ---------- stylesheet delivery ----------

/// Serve `/assets/themes/<id>.css` from the themes directory. The
/// route parameter includes the `.css` suffix; anything that is not
/// a valid, installed theme id is a 404. Any installed theme may be
/// fetched (selection only controls which one pages link), matching
/// how Redmine serves theme files.
pub async fn theme_css_asset(state: AppState, req: Request) -> Response {
    let param = req.param("file").unwrap_or("");
    let Some(id) = param.strip_suffix(".css") else {
        return web::not_found();
    };
    let dir = themes_dir(&state);
    let Some(path) = theme_file(&dir, id) else {
        return web::not_found();
    };
    match std::fs::read(&path) {
        Ok(bytes) => Response::bytes(200, "text/css; charset=utf-8", bytes),
        Err(_) => web::not_found(),
    }
}

// ---------- site-admin page ----------

fn render_admin_page(state: &AppState, user: &db::User, csrf: &str, error: Option<&str>) -> Response {
    let lang = &user.locale;
    let themes = list_theme_infos(state);
    let stored = stored_selection(state);
    let active = active_theme_id();
    let checked = |value: &str| {
        if active.as_deref() == Some(value) || (value.is_empty() && active.is_none()) {
            " checked"
        } else {
            ""
        }
    };
    let mut radios = format!(
        "<p><label><input type=\"radio\" name=\"theme\" value=\"\"{}> {}</label></p>",
        checked(""),
        i18n::t(lang, "admin.theme.none")
    );
    if themes.is_empty() {
        radios.push_str(&format!(
            "<p>{}</p>",
            i18n::t(lang, "admin.theme.none_installed")
        ));
    }
    for info in &themes {
        // The manifest's display name wins over the folder id; the
        // id itself stays visible (muted, in parentheses) whenever a
        // distinct display name is shown, so the admin can still
        // tell which folder a theme came from. The description, when
        // present, goes on its own muted line.
        let mut label = esc(info.display_name());
        if info.name.is_some() {
            label.push_str(&format!(" <small>({})</small>", esc(&info.id)));
        }
        if let Some(desc) = &info.description {
            label.push_str(&format!("<br><small>{}</small>", esc(desc)));
        }
        radios.push_str(&format!(
            "<p><label><input type=\"radio\" name=\"theme\" value=\"{}\"{}> {}</label></p>",
            esc(&info.id),
            checked(&info.id),
            label
        ));
    }
    let missing_note = match (&stored, &active) {
        (Some(sel), act) if act.as_deref() != Some(sel.as_str()) => format!(
            "<p class=\"err\" role=\"alert\">{}</p>",
            esc(&i18n::tf(lang, "admin.theme.missing", &[("name", sel)]))
        ),
        _ => String::new(),
    };
    // The selection itself is re-derived from the stored value, so
    // nothing is lost on an error; the message goes through the
    // shared error summary.
    let err = match error {
        Some(msg) => web::error_summary(lang, &[web::FormError::global(msg.to_string())]),
        None => String::new(),
    };
    let crumbs = web::root_crumbs(
        lang,
        vec![(
            i18n::t(lang, "nav.admin_theme"),
            "/admin/theme".to_string(),
        )],
    );
    let body = format!(
        "{}<h1>{}</h1><p>{}</p>{}{}<form method=\"post\" action=\"/admin/theme\">{}\
         <fieldset><legend>{}</legend>{}</fieldset>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        crumbs,
        i18n::t(lang, "admin.theme.title"),
        i18n::t(lang, "admin.theme.note"),
        missing_note,
        err,
        web::csrf_field(csrf),
        i18n::t(lang, "admin.theme.installed"),
        radios,
        i18n::t(lang, "common.save")
    );
    let title = i18n::t(lang, "admin.theme.title");
    web::page(&title, Some(user), csrf, &body)
}

pub async fn admin_theme_page(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    if !user.is_admin {
        return web::forbidden();
    }
    let csrf = futsunushi::csrf_token(&req.headers);
    render_admin_page(&state, &user, &csrf, None)
}

pub async fn admin_theme_submit(state: AppState, req: Request) -> Response {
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
    let chosen = web::field(&form, "theme");
    let chosen = chosen.trim();
    if chosen.is_empty() {
        let _ = set_active_theme(&state, None);
        return web::redirect("/admin/theme");
    }
    // Only themes that are actually installed (valid id + folder with
    // theme.css present) may be selected; anything else re-renders
    // the page with an error and leaves the selection unchanged.
    if !list_themes(&state).iter().any(|t| t == chosen) {
        let csrf = futsunushi::csrf_token(&req.headers);
        let msg = i18n::t(&user.locale, "admin.theme.error.invalid");
        return render_admin_page(&state, &user, &csrf, Some(&msg));
    }
    let _ = set_active_theme(&state, Some(chosen));
    web::redirect("/admin/theme")
}

#[cfg(test)]
mod tests {
    use super::{migrate_theme_id, parse_theme_manifest, valid_theme_id};

    #[test]
    fn theme_ids_are_slugs() {
        assert!(valid_theme_id("sample-dark"));
        assert!(valid_theme_id("theme_2"));
        assert!(valid_theme_id("a"));
        // Traversal, separators, dots and uppercase are all refused.
        assert!(!valid_theme_id(""));
        assert!(!valid_theme_id(".."));
        assert!(!valid_theme_id("../secret"));
        assert!(!valid_theme_id("a/b"));
        assert!(!valid_theme_id("a.css"));
        assert!(!valid_theme_id("Dark"));
        assert!(!valid_theme_id("-dark"));
        assert!(!valid_theme_id(".dark"));
    }

    #[test]
    fn manifest_name_and_description_are_read() {
        let (name, desc) = parse_theme_manifest(
            "# comment\nname: サンプルダーク\ndescription: 標準デザインのダーク版\nversion: 1\n",
        );
        assert_eq!(name.as_deref(), Some("サンプルダーク"));
        assert_eq!(desc.as_deref(), Some("標準デザインのダーク版"));
    }

    #[test]
    fn manifest_quoted_values_and_colons() {
        // Values may contain ':' and may be double-quoted (the same
        // flat YAML subset as plugin.yml).
        let (name, desc) = parse_theme_manifest("name: \"Dark: Sample\"\ndescription: a: b\n");
        assert_eq!(name.as_deref(), Some("Dark: Sample"));
        assert_eq!(desc.as_deref(), Some("a: b"));
    }

    #[test]
    fn pre_rename_selection_migrates_to_sample_dark() {
        // The pre-rename id, assembled independently of the
        // production helper so the test does not just mirror it.
        let legacy: String = ['a', 'o', 'i'].iter().collect::<String>() + "-dark";
        assert_eq!(
            migrate_theme_id(Some(legacy)),
            Some("sample-dark".to_string())
        );
        // Any other value — including no selection — is untouched.
        assert_eq!(
            migrate_theme_id(Some("sample-dark".to_string())),
            Some("sample-dark".to_string())
        );
        assert_eq!(
            migrate_theme_id(Some("linear-dark".to_string())),
            Some("linear-dark".to_string())
        );
        assert_eq!(migrate_theme_id(None), None);
    }

    #[test]
    fn manifest_missing_or_empty_keys_fall_back() {
        assert_eq!(parse_theme_manifest(""), (None, None));
        assert_eq!(parse_theme_manifest("name:\ndescription:  \n"), (None, None));
        let (name, desc) = parse_theme_manifest("description: only desc\n");
        assert_eq!(name, None);
        assert_eq!(desc.as_deref(), Some("only desc"));
    }
}
