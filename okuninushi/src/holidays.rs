//! Site holiday calendar.
//!
//! Holidays are site-wide dates with names, stored in the
//! `holidays` table (see db.rs). They exist so the monthly
//! timesheet can colour holiday columns and label them, the way
//! redmine_work_time colours days registered in `wt_holidays` —
//! except that Okuninushi's holidays carry names, because they are
//! normally populated from a public holiday API.
//!
//! The site admin manages the calendar on `/admin/holidays`
//! (site admins only, like `/admin/theme`):
//!
//! - **Fetch from an API**: the admin stores an API URL and presses
//!   "fetch"; the server downloads the document and upserts every
//!   entry by date. Two JSON shapes are accepted (documented in the
//!   README and docs/migration.md):
//!     1. a date -> name map: `{"2026-01-01": "元日", ...}` — the
//!        shape of https://holidays-jp.github.io/api/v1/date.json
//!     2. an array of objects: `[{"date": "2026-01-01", "name": "元日"}]`
//!   The fetch never deletes anything, and never renames a holiday
//!   that was registered manually (see `db::upsert_holiday`).
//! - **Manual entries**: add / delete individual dates by hand.
//!   Manual entries are marked `source = "manual"` and are protected
//!   from API overwrites as described above.
//!
//! Fetch implementation: the download shells out to `curl` — the
//! same subprocess pattern the project already uses for git — so no
//! new crate dependency (and no TLS stack) is added to okuninushi.
//! Safety rails: http/https only (checked here and enforced again
//! via curl's `--proto`), at most 3 redirects, a 15-second timeout,
//! a 2 MiB body cap and a 5000-entry cap. Only site admins can
//! trigger a fetch, and the URL is a site setting they typed
//! themselves.

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::db;
use crate::i18n;
use crate::web::{self, esc};
use crate::AppState;

/// Site-setting key holding the holiday API URL.
pub const API_URL_SETTING: &str = "holiday_api_url";

/// Hard cap on the fetched document (the Japanese date.json for all
/// years is a few hundred KiB; 2 MiB leaves generous headroom).
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Hard cap on entries taken from one fetch.
const MAX_ENTRIES: usize = 5000;
/// Cap on a holiday name, in characters.
const MAX_NAME_CHARS: usize = 200;

// ---------- dates ----------

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Strict `YYYY-MM-DD` validation: exact shape plus a real calendar
/// date (2026-02-29 is rejected, 2028-02-29 is not).
pub fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    if !s.chars().all(|c| c.is_ascii_digit() || c == '-') {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (
        s[0..4].parse::<i64>(),
        s[5..7].parse::<i64>(),
        s[8..10].parse::<i64>(),
    ) else {
        return false;
    };
    (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m)
}

/// (year, month, day) of a Unix timestamp in the current
/// display time zone
/// (Howard Hinnant's civil-from-days algorithm).
fn civil_from_unix(ts: i64) -> (i64, i64, i64) {
    let shifted = crate::tz::current_tz().shift(ts);
    let z = shifted.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The current year in the display time zone: around New Year
/// this is the viewer's year, not the UTC year, so the admin
/// page opens on the year the viewer is actually in.
fn current_year() -> i64 {
    civil_from_unix(db::now_unix()).0
}

// ---------- minimal JSON ----------
//
// A small recursive-descent parser, just enough for holiday API
// documents (the same approach as backup.rs's manifest parser; no
// external JSON crate exists in this workspace).

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

struct JParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> JParser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.b.get(self.i).copied()
    }

    fn value(&mut self) -> Result<Json, String> {
        match self.peek().ok_or_else(|| "unexpected end of JSON".to_string())? {
            b'{' => {
                self.i += 1;
                let mut pairs = Vec::new();
                if self.peek() == Some(b'}') {
                    self.i += 1;
                    return Ok(Json::Obj(pairs));
                }
                loop {
                    let key = match self.value()? {
                        Json::Str(s) => s,
                        _ => return Err("object key must be a string".into()),
                    };
                    if self.peek() != Some(b':') {
                        return Err("expected ':' in object".into());
                    }
                    self.i += 1;
                    let val = self.value()?;
                    pairs.push((key, val));
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(Json::Obj(pairs));
                        }
                        _ => return Err("expected ',' or '}' in object".into()),
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Ok(Json::Arr(items));
                }
                loop {
                    items.push(self.value()?);
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Json::Arr(items));
                        }
                        _ => return Err("expected ',' or ']' in array".into()),
                    }
                }
            }
            b'"' => Ok(Json::Str(self.string()?)),
            b't' => {
                self.lit("true")?;
                Ok(Json::Bool(true))
            }
            b'f' => {
                self.lit("false")?;
                Ok(Json::Bool(false))
            }
            b'n' => {
                self.lit("null")?;
                Ok(Json::Null)
            }
            _ => self.number(),
        }
    }

    fn lit(&mut self, word: &str) -> Result<(), String> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(())
        } else {
            Err(format!("invalid literal, expected {word}"))
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.i;
        while self.i < self.b.len()
            && matches!(self.b[self.i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
        {
            self.i += 1;
        }
        let text = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| "bad number".to_string())?;
        text.parse::<f64>()
            .map(Json::Num)
            .map_err(|_| format!("bad number '{text}'"))
    }

    fn string(&mut self) -> Result<String, String> {
        // Assumes the current byte is the opening quote.
        self.i += 1;
        let mut out = String::new();
        loop {
            let b = *self.b.get(self.i).ok_or_else(|| "unterminated string".to_string())?;
            self.i += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = *self.b.get(self.i).ok_or_else(|| "unterminated escape".to_string())?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = |p: &Self| -> Result<u32, String> {
                                let s = p
                                    .b
                                    .get(p.i..p.i + 4)
                                    .ok_or_else(|| "short \\u escape".to_string())?;
                                let s = std::str::from_utf8(s).map_err(|_| "bad \\u escape".to_string())?;
                                u32::from_str_radix(s, 16).map_err(|_| "bad \\u escape".to_string())
                            };
                            let mut code = hex(self)?;
                            self.i += 4;
                            if (0xD800..0xDC00).contains(&code) {
                                // Possible surrogate pair.
                                if self.b.get(self.i) == Some(&b'\\')
                                    && self.b.get(self.i + 1) == Some(&b'u')
                                {
                                    self.i += 2;
                                    let lo = hex(self)?;
                                    self.i += 4;
                                    if (0xDC00..0xE000).contains(&lo) {
                                        code = 0x10000
                                            + ((code - 0xD800) << 10)
                                            + (lo - 0xDC00);
                                    } else {
                                        return Err("bad surrogate pair".into());
                                    }
                                } else {
                                    return Err("lone surrogate".into());
                                }
                            }
                            out.push(char::from_u32(code).ok_or_else(|| "bad \\u code point".to_string())?);
                        }
                        _ => return Err("bad escape".into()),
                    }
                }
                _ => {
                    // Raw byte: copy the whole UTF-8 sequence verbatim.
                    let need = if b < 0x80 {
                        1
                    } else if b >> 5 == 0b110 {
                        2
                    } else if b >> 4 == 0b1110 {
                        3
                    } else {
                        4
                    };
                    let chunk = self
                        .b
                        .get(self.i - 1..self.i - 1 + need)
                        .ok_or_else(|| "invalid UTF-8 in string".to_string())?;
                    out.push_str(
                        std::str::from_utf8(chunk).map_err(|_| "invalid UTF-8 in string".to_string())?,
                    );
                    self.i += need - 1;
                }
            }
        }
    }
}

fn parse_json(text: &[u8]) -> Result<Json, String> {
    let mut p = JParser { b: text, i: 0 };
    let v = p.value()?;
    p.ws();
    if p.i != text.len() {
        return Err("trailing bytes after JSON value".into());
    }
    Ok(v)
}

/// Extract (date, name) pairs from a holiday API document. Accepted
/// shapes: a top-level object mapping `YYYY-MM-DD` to a name string,
/// or a top-level array of `{"date": ..., "name": ...}` objects.
/// Date validity is the caller's job; this only checks the shape.
fn parse_holiday_payload(text: &[u8]) -> Result<Vec<(String, String)>, String> {
    let root = parse_json(text)?;
    let mut out = Vec::new();
    match root {
        Json::Obj(pairs) => {
            for (k, v) in pairs {
                match v {
                    Json::Str(name) => out.push((k, name)),
                    _ => return Err("map values must be name strings".into()),
                }
            }
        }
        Json::Arr(items) => {
            for item in items {
                let Json::Obj(fields) = item else {
                    return Err("array items must be objects".into());
                };
                let get = |key: &str| {
                    fields
                        .iter()
                        .find(|(k, _)| k == key)
                        .and_then(|(_, v)| match v {
                            Json::Str(s) => Some(s.clone()),
                            _ => None,
                        })
                };
                match (get("date"), get("name")) {
                    (Some(d), Some(n)) => out.push((d, n)),
                    _ => return Err("array items need string 'date' and 'name'".into()),
                }
            }
        }
        _ => return Err("top level must be an object or an array".into()),
    }
    Ok(out)
}

// ---------- fetching ----------

/// Download `url` with curl and extract the holiday entries.
/// Returns the raw (date, name) pairs; date validation and the
/// entry cap are applied by the caller via `validate_entries`.
fn fetch_holiday_document(url: &str) -> Result<Vec<(String, String)>, String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("url must start with http:// or https://".into());
    }
    let output = std::process::Command::new("curl")
        .args([
            "-sS",
            "--fail",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-redirs",
            "3",
            "--max-time",
            "15",
            "--max-filesize",
            &MAX_BODY_BYTES.to_string(),
            "-A",
            "Okuninushi holiday fetch",
            url,
        ])
        .output()
        .map_err(|e| format!("could not run curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail: String = stderr.trim().chars().take(200).collect();
        return Err(format!("curl failed: {detail}"));
    }
    if output.stdout.len() > MAX_BODY_BYTES {
        return Err("document too large".into());
    }
    parse_holiday_payload(&output.stdout)
}

/// Split fetched pairs into valid entries and a count of rejected
/// ones (bad dates, empty or overlong names, duplicates within the
/// document, and anything past the entry cap).
fn validate_entries(pairs: Vec<(String, String)>) -> (Vec<(String, String)>, usize) {
    let mut seen = std::collections::HashSet::new();
    let mut valid = Vec::new();
    let mut rejected = 0usize;
    for (date, name) in pairs {
        let name = name.trim().to_string();
        if !valid_date(&date)
            || name.is_empty()
            || name.chars().count() > MAX_NAME_CHARS
            || !seen.insert(date.clone())
            || valid.len() >= MAX_ENTRIES
        {
            rejected += 1;
            continue;
        }
        valid.push((date, name));
    }
    (valid, rejected)
}

// ---------- site-admin page ----------

fn stored_api_url(state: &AppState) -> String {
    let conn = state.db.lock().unwrap();
    db::site_setting(&conn, API_URL_SETTING)
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn source_label(lang: &str, source: &str) -> String {
    let key = match source {
        "api" => "admin.holidays.source.api",
        "import" => "admin.holidays.source.import",
        _ => "admin.holidays.source.manual",
    };
    i18n::t(lang, key).to_string()
}

#[allow(clippy::too_many_arguments)]
fn render_admin_page(
    state: &AppState,
    user: &db::User,
    csrf: &str,
    year: i64,
    notice: Option<&str>,
    error: Option<&str>,
    form_url: &str,
    form_date: &str,
    form_name: &str,
) -> Response {
    let lang = &user.locale;
    let holidays = {
        let conn = state.db.lock().unwrap();
        db::holidays_in_year(&conn, year).unwrap_or_default()
    };
    let mut rows = String::new();
    if holidays.is_empty() {
        rows = format!(
            "<tr><td colspan=\"4\">{}</td></tr>",
            i18n::t(lang, "admin.holidays.empty")
        );
    }
    for h in &holidays {
        rows.push_str(&format!(
            "<tr><td>{date}</td><td>{name}</td><td>{source}</td>\
             <td><form method=\"post\" action=\"/admin/holidays/delete\" class=\"inline-form\">\
             {csrf}<input type=\"hidden\" name=\"date\" value=\"{date}\">\
             <button type=\"submit\">{delete_label}</button></form></td></tr>",
            date = esc(&h.date),
            name = esc(&h.name),
            source = esc(&source_label(lang, &h.source)),
            csrf = web::csrf_field(csrf),
            delete_label = i18n::t(lang, "admin.holidays.delete"),
        ));
    }
    let notice_html = match notice {
        Some(msg) => format!("<p class=\"notice\">{}</p>", esc(msg)),
        None => String::new(),
    };
    let err_html = match error {
        Some(msg) => web::error_summary(lang, &[web::FormError::global(msg.to_string())]),
        None => String::new(),
    };
    let crumbs = web::root_crumbs(
        lang,
        vec![(
            i18n::t(lang, "nav.admin_holidays"),
            "/admin/holidays".to_string(),
        )],
    );
    let body = format!(
        "{crumbs}<h1>{title}</h1><p>{note}</p>{notice}{err}\
         <h2>{api_heading}</h2>\
         <form method=\"post\" action=\"/admin/holidays/fetch\" class=\"vform\">\
         {csrf}<p><label for=\"field-url\">{url_label}</label> \
         <input type=\"url\" id=\"field-url\" name=\"url\" value=\"{form_url}\" size=\"60\"></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{fetch_label}</button></p></form>\
         <h2>{add_heading}</h2>\
         <form method=\"post\" action=\"/admin/holidays\" class=\"vform\">\
         {csrf}<p><label for=\"field-date\">{date_label}</label> \
         <input type=\"date\" id=\"field-date\" name=\"date\" value=\"{form_date}\"> \
         <label for=\"field-name\">{name_label}</label> \
         <input type=\"text\" id=\"field-name\" name=\"name\" value=\"{form_name}\" size=\"30\"></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{add_label}</button></p></form>\
         <h2>{list_heading}</h2>\
         <p class=\"sheet-nav\"><a href=\"/admin/holidays?year={prev_year}\">{prev_label}</a> \
         <strong>{year}</strong> \
         <a href=\"/admin/holidays?year={next_year}\">{next_label}</a></p>\
         <div class=\"tbl-wrap\"><table class=\"list\">\
         <tr><th>{date_label}</th><th>{name_label}</th><th>{source_label}</th><th></th></tr>\
         {rows}</table></div>",
        crumbs = crumbs,
        title = i18n::t(lang, "admin.holidays.title"),
        note = i18n::t(lang, "admin.holidays.note"),
        notice = notice_html,
        err = err_html,
        api_heading = i18n::t(lang, "admin.holidays.api_heading"),
        csrf = web::csrf_field(csrf),
        url_label = i18n::t(lang, "admin.holidays.api_url"),
        form_url = esc(form_url),
        fetch_label = i18n::t(lang, "admin.holidays.fetch"),
        add_heading = i18n::t(lang, "admin.holidays.add_heading"),
        date_label = i18n::t(lang, "admin.holidays.date"),
        form_date = esc(form_date),
        name_label = i18n::t(lang, "admin.holidays.name"),
        form_name = esc(form_name),
        add_label = i18n::t(lang, "admin.holidays.add"),
        list_heading = i18n::t(lang, "admin.holidays.list"),
        prev_year = year - 1,
        prev_label = i18n::t(lang, "admin.holidays.prev_year"),
        year = year,
        next_year = year + 1,
        next_label = i18n::t(lang, "admin.holidays.next_year"),
        source_label = i18n::t(lang, "admin.holidays.source"),
        rows = rows,
    );
    let title = i18n::t(lang, "admin.holidays.title");
    web::page(&title, Some(user), csrf, &body)
}

fn require_admin(state: &AppState, req: &Request) -> Result<db::User, Response> {
    let user = web::require_user(state, &req.headers)?;
    if !user.is_admin {
        return Err(web::forbidden());
    }
    Ok(user)
}

fn parse_year(raw: Option<&str>) -> i64 {
    match raw.and_then(|s| s.parse::<i64>().ok()) {
        Some(y) if (1900..=2200).contains(&y) => y,
        _ => current_year(),
    }
}

pub async fn admin_holidays_page(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let year = parse_year(req.query_get("year"));
    let url = stored_api_url(&state);
    render_admin_page(&state, &user, &csrf, year, None, None, &url, "", "")
}

pub async fn admin_holidays_add(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let date = web::field(&form, "date");
    let name = web::field(&form, "name");
    let name = name.trim().to_string();
    let csrf = futsunushi::csrf_token(&req.headers);
    let url = stored_api_url(&state);
    if !valid_date(&date) {
        let msg = i18n::t(&user.locale, "admin.holidays.error.date");
        return render_admin_page(
            &state, &user, &csrf, current_year(),
            None, Some(&msg), &url, &date, &name,
        );
    }
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        let msg = i18n::t(&user.locale, "admin.holidays.error.name");
        let year = date[..4].parse().unwrap_or_else(|_| current_year());
        return render_admin_page(
            &state, &user, &csrf, year, None, Some(&msg), &url, &date, &name,
        );
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::upsert_holiday(&conn, &date, &name, "manual");
    }
    let year = &date[..4];
    web::redirect(&format!("/admin/holidays?year={year}"))
}

pub async fn admin_holidays_fetch(state: AppState, req: Request) -> Response {
    let user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let url = web::field(&form, "url");
    let url = url.trim().to_string();
    let csrf = futsunushi::csrf_token(&req.headers);
    let year = current_year();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        let msg = i18n::t(&user.locale, "admin.holidays.error.url");
        return render_admin_page(&state, &user, &csrf, year, None, Some(&msg), &url, "", "");
    }
    // The URL is a site setting: keep what the admin typed even if
    // this particular fetch goes on to fail.
    {
        let conn = state.db.lock().unwrap();
        let _ = db::set_site_setting(&conn, API_URL_SETTING, Some(&url));
    }
    match fetch_holiday_document(&url) {
        Ok(pairs) => {
            let (entries, rejected) = validate_entries(pairs);
            let (mut added, mut updated, mut kept) = (0usize, 0usize, 0usize);
            {
                let conn = state.db.lock().unwrap();
                for (date, name) in &entries {
                    match db::upsert_holiday(&conn, date, name, "api") {
                        Ok(db::HolidayUpsert::Added) => added += 1,
                        Ok(db::HolidayUpsert::Updated) => updated += 1,
                        Ok(db::HolidayUpsert::KeptManual) => kept += 1,
                        Err(_) => {}
                    }
                }
            }
            let msg = i18n::tf(
                &user.locale,
                "admin.holidays.fetch_result",
                &[
                    ("added", &added.to_string()),
                    ("updated", &updated.to_string()),
                    ("kept", &kept.to_string()),
                    ("rejected", &rejected.to_string()),
                ],
            );
            render_admin_page(&state, &user, &csrf, year, Some(&msg), None, &url, "", "")
        }
        Err(e) => {
            let msg = i18n::tf(
                &user.locale,
                "admin.holidays.error.fetch",
                &[("detail", &e)],
            );
            render_admin_page(&state, &user, &csrf, year, None, Some(&msg), &url, "", "")
        }
    }
}

pub async fn admin_holidays_delete(state: AppState, req: Request) -> Response {
    let _user = match require_admin(&state, &req) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let date = web::field(&form, "date");
    if valid_date(&date) {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_holiday(&conn, &date);
        let year = &date[..4];
        return web::redirect(&format!("/admin/holidays?year={year}"));
    }
    web::redirect("/admin/holidays")
}

#[cfg(test)]
mod tests {
    use super::{parse_holiday_payload, valid_date, validate_entries};

    #[test]
    fn dates_are_strictly_validated() {
        assert!(valid_date("2026-01-01"));
        assert!(valid_date("2028-02-29")); // leap year
        assert!(!valid_date("2026-02-29"));
        assert!(!valid_date("2026-13-01"));
        assert!(!valid_date("2026-00-10"));
        assert!(!valid_date("2026-1-1"));
        assert!(!valid_date("2026/01/01"));
        assert!(!valid_date("abcd-01-01"));
        assert!(!valid_date(""));
    }

    #[test]
    fn map_format_is_accepted() {
        let pairs = parse_holiday_payload(
            "{\"2026-01-01\": \"元日\", \"2026-01-12\": \"成人の日\"}".as_bytes(),
        )
        .unwrap();
        assert_eq!(
            pairs,
            vec![
                ("2026-01-01".to_string(), "元日".to_string()),
                ("2026-01-12".to_string(), "成人の日".to_string()),
            ]
        );
    }

    #[test]
    fn array_format_is_accepted() {
        let pairs = parse_holiday_payload(
            "[{\"date\": \"2026-05-03\", \"name\": \"憲法記念日\"}]".as_bytes(),
        )
        .unwrap();
        assert_eq!(
            pairs,
            vec![("2026-05-03".to_string(), "憲法記念日".to_string())]
        );
    }

    #[test]
    fn bad_shapes_are_rejected() {
        assert!(parse_holiday_payload("42".as_bytes()).is_err());
        assert!(parse_holiday_payload("{\"2026-01-01\": 3}".as_bytes()).is_err());
        assert!(parse_holiday_payload("[{\"date\": \"2026-01-01\"}]".as_bytes()).is_err());
        assert!(parse_holiday_payload("{oops".as_bytes()).is_err());
    }

    #[test]
    fn validation_drops_bad_dates_and_duplicates() {
        let (valid, rejected) = validate_entries(vec![
            ("2026-01-01".into(), "元日".into()),
            ("2026-02-30".into(), "存在しない日".into()),
            ("2026-01-01".into(), "重複".into()),
            ("2026-05-05".into(), "  ".into()),
        ]);
        assert_eq!(valid, vec![("2026-01-01".to_string(), "元日".to_string())]);
        assert_eq!(rejected, 3);
    }
}
