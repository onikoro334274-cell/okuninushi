//! mikazuchi-import: import a migration export into an Okuninushi data directory.
//!
//! The export is produced by the fetch scripts in `migration/`
//! (fetch_gitlab.py / fetch_redmine.py / fetch_redmine_kb.py /
//! fetch_redmine_wt.py) and consists of JSON files plus git bare
//! mirrors.  See docs/migration.md for the format and the full
//! behaviour contract.  In short:
//!
//!   mikazuchi-import <export-dir> <data-dir> [--mapping FILE]
//!                 [--force] [--incremental [--sync-updates]
//!                 [--sync-deletes]] [--owner LOGIN] [--report FILE]
//!                 [--project-map SOURCE=TARGET ...]
//!
//! - --project-map SOURCE=TARGET merges the export project SOURCE
//!   into the project that already exists under the key TARGET
//!   instead of creating a new project (repeatable; SOURCE is the
//!   export project key, for Redmine its project identifier).  The
//!   merge is append-only like an incremental import, except that
//!   an issue is recognised as already imported only through the
//!   import baseline recorded for that source, never by its number
//!   alone: a source issue whose number is taken in the target by
//!   an unrelated issue is imported under a free number, and the
//!   old -> new assignment is listed in the report
//!   (issues_renumbered_detail).  --sync-updates / --sync-deletes
//!   are not applied to mapped projects.
//!
//! - Refuses to run while the server holds <data-dir>/okuninushi.lock
//!   (same rule as `okuninushi backup restore`).
//! - Refuses (exit 1, nothing written) when an export project's key
//!   already exists in the target, unless --force is given, in which
//!   case conflicting projects are skipped and the rest imported.
//! - Passwords are never migrated: created users get random passwords
//!   that are written ONLY to the report file (mode 0600).
//! - kb.json (Redmine knowledgebase extraction) is imported into
//!   Okuninushi's knowledge-base tables (kb_categories / kb_articles /
//!   kb_article_versions, DESIGN.md section 6).  kb_global.json
//!   (articles whose project is unknown) is imported only when
//!   --kb-project names the destination project.
//! - Pull requests are never dropped silently over a missing branch:
//!   merged PRs whose branch is not in the mirror are imported as
//!   records (listed in the report), other branch-missing PRs are
//!   skipped but listed with reasons.
//! - Bulk work runs in Omoikane batches (one fsync per project /
//!   pass instead of one per row) without changing Omoikane's
//!     durability defaults; a failed project rolls back all its
//!     imported rows.
//! - work_time.json (redmine_work_time plugin tables) is mostly
//!   preserved in the export only, and the report records those row
//!   counts as "preserved_only". The exceptions are `wt_holidays`
//!     and `wt_daily_memos`: Okuninushi has a holiday
//!   calendar, so active (not soft-deleted) rows are imported into
//!   the `holidays` table with source "import" (dates already
//!     registered are kept); Okuninushi also has a daily-memo
//!   table (the timesheet shows them), so memo rows whose author
//!   was imported are imported into `daily_memos` (a (user, date)
//!   pair already present is kept).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use omoikane::{ColType, Column, Db, Patch, Row, Value};
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;

// ===========================================================================
// Minimal JSON (the omoikane crate's JSON type is not public, and this tool
// must stay dependency-light): parser + serializer + accessors.
// ===========================================================================

#[derive(Clone, Debug, PartialEq)]
enum J {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    fn get(&self, key: &str) -> Option<&J> {
        match self {
            J::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            J::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_i64(&self) -> Option<i64> {
        match self {
            J::Num(n) => Some(*n as i64),
            J::Str(s) => s.parse().ok(),
            _ => None,
        }
    }
    fn as_f64(&self) -> Option<f64> {
        match self {
            J::Num(n) => Some(*n),
            J::Str(s) => s.parse().ok(),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            J::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn as_arr(&self) -> Option<&Vec<J>> {
        match self {
            J::Arr(items) => Some(items),
            _ => None,
        }
    }
    fn is_null(&self) -> bool {
        matches!(self, J::Null)
    }
    fn str_or(&self, key: &str, default: &str) -> String {
        self.get(key).and_then(|v| v.as_str()).unwrap_or(default).to_string()
    }
    fn to_json(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }
    fn write(&self, out: &mut String) {
        match self {
            J::Null => out.push_str("null"),
            J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            J::Num(n) => {
                if n.fract() == 0.0 && n.abs() < 9.0e15 {
                    out.push_str(&format!("{}", *n as i64));
                } else {
                    out.push_str(&format!("{n}"));
                }
            }
            J::Str(s) => write_json_string(out, s),
            J::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            J::Obj(pairs) => {
                out.push('{');
                for (i, (k, v)) in pairs.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(out, k);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn parse(text: &'a str) -> Result<J, String> {
        let mut p = JsonParser { bytes: text.as_bytes(), pos: 0 };
        p.skip_ws();
        let value = p.value()?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err(format!("trailing data at byte {}", p.pos));
        }
        Ok(value)
    }
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r') {
            self.pos += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn value(&mut self) -> Result<J, String> {
        match self.peek().ok_or("unexpected end of input")? {
            b'{' => {
                self.pos += 1;
                let mut pairs = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(J::Obj(pairs));
                }
                loop {
                    self.skip_ws();
                    let key = match self.value()? {
                        J::Str(s) => s,
                        _ => return Err("object key must be a string".into()),
                    };
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err("expected ':' in object".into());
                    }
                    self.pos += 1;
                    self.skip_ws();
                    let val = self.value()?;
                    pairs.push((key, val));
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(J::Obj(pairs));
                        }
                        _ => return Err("expected ',' or '}' in object".into()),
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(J::Arr(items));
                }
                loop {
                    self.skip_ws();
                    items.push(self.value()?);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(J::Arr(items));
                        }
                        _ => return Err("expected ',' or ']' in array".into()),
                    }
                }
            }
            b'"' => Ok(J::Str(self.string()?)),
            b't' => self.literal("true", J::Bool(true)),
            b'f' => self.literal("false", J::Bool(false)),
            b'n' => self.literal("null", J::Null),
            _ => self.number(),
        }
    }
    fn literal(&mut self, text: &str, value: J) -> Result<J, String> {
        if self.bytes[self.pos..].starts_with(text.as_bytes()) {
            self.pos += text.len();
            Ok(value)
        } else {
            Err(format!("invalid literal at byte {}", self.pos))
        }
    }
    fn number(&mut self) -> Result<J, String> {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "bad number")?;
        text.parse::<f64>().map(J::Num).map_err(|_| format!("bad number '{text}'"))
    }
    fn string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected string".into());
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            let c = self.peek().ok_or("unterminated string")?;
            self.pos += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.peek().ok_or("unterminated escape")?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            if (0xD800..0xDC00).contains(&hi) {
                                if self.peek() == Some(b'\\') {
                                    self.pos += 1;
                                    if self.peek() == Some(b'u') {
                                        self.pos += 1;
                                        let lo = self.hex4()?;
                                        let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                                        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                        continue;
                                    }
                                    return Err("bad surrogate pair".into());
                                }
                                out.push('\u{FFFD}');
                            } else {
                                out.push(char::from_u32(hi).unwrap_or('\u{FFFD}'));
                            }
                        }
                        _ => return Err("bad escape".into()),
                    }
                }
                _ => {
                    // Copy the full UTF-8 sequence for this code point.
                    let start = self.pos - 1;
                    let len = utf8_len(self.bytes[start]);
                    let end = start + len;
                    let chunk = std::str::from_utf8(&self.bytes[start..end])
                        .map_err(|_| "invalid utf-8 in string")?;
                    out.push_str(chunk);
                    self.pos = end;
                }
            }
        }
    }
    fn hex4(&mut self) -> Result<u32, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("bad \\u escape".into());
        }
        let text = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).map_err(|_| "bad \\u")?;
        self.pos += 4;
        u32::from_str_radix(text, 16).map_err(|_| "bad \\u escape".into())
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

fn load_json_file(path: &Path) -> Result<J, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    JsonParser::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn load_json_opt(path: &Path) -> Option<J> {
    if path.exists() {
        load_json_file(path).ok()
    } else {
        None
    }
}

// ===========================================================================
// Time / slug helpers
// ===========================================================================

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parse an ISO-8601 timestamp ("2024-02-01T09:00:00Z", offsets allowed,
/// date-only allowed) into Unix seconds.  Naive values are read as UTC.
fn parse_iso(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.len() < 10 {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: i64 = text.get(5..7)?.parse().ok()?;
    let day: i64 = text.get(8..10)?.parse().ok()?;
    let mut secs = days_from_civil(year, month, day) * 86400;
    if text.len() >= 19 && (text.as_bytes()[10] == b'T' || text.as_bytes()[10] == b' ') {
        let hh: i64 = text.get(11..13)?.parse().ok()?;
        let mm: i64 = text.get(14..16)?.parse().ok()?;
        let ss: i64 = text.get(17..19)?.parse().ok()?;
        secs += hh * 3600 + mm * 60 + ss;
        // Timezone part: the first 'Z', '+' or '-' at or after position
        // 19 (fractional seconds may precede it).
        let rest = &text[19..];
        if let Some(z) = rest.find(['+', '-']) {
            let offset = &rest[z..];
            let sign: i64 = if offset.starts_with('+') { 1 } else { -1 };
            let digits: String = offset[1..].chars().filter(|c| *c != ':').collect();
            if digits.len() >= 4 {
                let oh: i64 = digits[0..2].parse().ok()?;
                let om: i64 = digits[2..4].parse().ok()?;
                secs -= sign * (oh * 3600 + om * 60);
            }
        }
    }
    Some(secs)
}

fn iso_or(text: Option<&str>, fallback: i64) -> i64 {
    text.and_then(parse_iso).unwrap_or(fallback)
}

const RESERVED_KEYS: &[&str] = &[
    "login", "register", "logout", "projects", "settings", "admin", "api", "new", "assets",
];

/// Same rule as okuninushi's auth::valid_slug.
fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn sanitise_slug(raw: &str, fallback_suffix: &str) -> String {
    let mut out = String::new();
    for c in raw.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if c == '-' || c == '_' || c == '.' {
            out.push(c);
        } else {
            out.push('-');
        }
    }
    while out.starts_with('-') || out.starts_with('.') {
        out.remove(0);
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 64 {
        out.truncate(64);
    }
    if out.is_empty() || RESERVED_KEYS.contains(&out.as_str()) {
        out = format!("{out}{fallback_suffix}");
        if out.is_empty() || !valid_slug(&out) {
            out = fallback_suffix.trim_start_matches('-').to_string();
        }
    }
    out
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ===========================================================================
// Schema (mirrors okuninushi::db ALL_TABLES / SCHEMA_STEPS at the time of
// writing; okuninushi's own init_schema creates anything missing on boot,
// and the migration smoke test boots the real server on imported data,
// so drift is caught there).
// ===========================================================================

use ColType::{Float as F, Int as I, Text as T};

const TABLES: &[(&str, &[(&str, ColType)])] = &[
    ("users", &[("login", T), ("display_name", T), ("password_hash", T), ("is_admin", I), ("is_ai", I), ("created_at", I), ("locale", T)]),
    ("sessions", &[("token_hash", T), ("user_id", I), ("created_at", I), ("expires_at", I)]),
    ("ssh_keys", &[("user_id", I), ("name", T), ("public_key", T), ("created_at", I)]),
    ("api_tokens", &[("user_id", I), ("name", T), ("token_hash", T), ("scopes", T), ("last_used_at", I), ("created_at", I)]),
    ("projects", &[("key", T), ("name", T), ("description", T), ("owner_id", I), ("created_at", I), ("wip_limit", I), ("ai_merge_allowed", I), ("ai_direct_push_allowed", I)]),
    ("project_members", &[("project_id", I), ("user_id", I), ("role", T)]),
    ("repositories", &[("project_id", I), ("name", T), ("disk_path", T), ("default_branch", T), ("created_at", I)]),
    ("trackers", &[("name", T), ("position", I)]),
    ("issue_statuses", &[("name", T), ("is_closed", I), ("position", I)]),
    ("status_transitions", &[("tracker_id", I), ("from_status_id", I), ("to_status_id", I)]),
    ("issues", &[("project_id", I), ("number", I), ("tracker_id", I), ("status_id", I), ("subject", T), ("description", T), ("author_id", I), ("assignee_id", I), ("priority", I), ("start_date", T), ("due_date", T), ("estimated_hours", F), ("done_ratio", I), ("parent_issue_id", I), ("created_at", I), ("updated_at", I)]),
    ("journals", &[("issue_id", I), ("user_id", I), ("comment", T), ("details", T), ("created_at", I)]),
    ("issue_commits", &[("issue_id", I), ("repository_id", I), ("commit_hash", T)]),
    ("time_entries", &[("issue_id", I), ("user_id", I), ("spent_on", T), ("hours", F), ("activity", T), ("comment", T), ("created_at", I)]),
    ("wiki_pages", &[("project_id", I), ("title", T), ("parent_id", I), ("current_version", I), ("created_by", I), ("created_at", I), ("updated_at", I)]),
    ("wiki_versions", &[("page_id", I), ("version", I), ("body", T), ("author_id", I), ("comment", T), ("created_at", I)]),
    ("wiki_attachments", &[("page_id", I), ("filename", T), ("orig_name", T), ("content_type", T), ("size", I), ("uploaded_by", I), ("created_at", I)]),
    ("pull_requests", &[("repository_id", I), ("number", I), ("source_branch", T), ("target_branch", T), ("title", T), ("body", T), ("status", T), ("author_id", I), ("merged_by", I), ("merged_at", I), ("merge_method", T), ("created_at", I), ("updated_at", I)]),
    ("pr_comments", &[("pr_id", I), ("user_id", I), ("path", T), ("line", I), ("kind", T), ("body", T), ("created_at", I)]),
    ("pr_issue_links", &[("pr_id", I), ("issue_id", I)]),
    ("pr_reviewers", &[("pr_id", I), ("user_id", I)]),
    ("wiki_deletions", &[("page_id", I), ("user_id", I), ("created_at", I)]),
    ("kb_categories", &[("project_id", I), ("name", T), ("description", T), ("parent_id", I), ("position", I), ("created_by", I), ("created_at", I), ("updated_at", I)]),
    ("kb_articles", &[("project_id", I), ("category_id", I), ("title", T), ("current_version", I), ("author_id", I), ("created_at", I), ("updated_at", I)]),
    ("kb_article_versions", &[("article_id", I), ("version", I), ("body", T), ("author_id", I), ("comment", T), ("created_at", I)]),
    ("project_plugins", &[("project_id", I), ("plugin_id", T), ("enabled", I)]),
    ("plugin_settings", &[("project_id", I), ("plugin_id", T), ("key", T), ("value", T)]),
    ("plugin_deliveries", &[("project_id", I), ("plugin_id", T), ("event", T), ("ok", I), ("detail", T), ("created_at", I)]),
    ("plugin_audit", &[("project_id", I), ("plugin_id", T), ("action", T), ("user_id", I), ("detail", T), ("created_at", I)]),
    ("site_settings", &[("key", T), ("value", T)]),
    ("user_password_flags", &[("user_id", I), ("must_change", I)]),
    ("holidays", &[("date", T), ("name", T), ("source", T), ("created_at", I), ("updated_at", I)]),
    ("daily_memos", &[("user_id", I), ("date", T), ("memo", T), ("created_at", I), ("updated_at", I)]),
    ("schema_meta", &[("name", T), ("applied_at", I)]),
    ("search_docs", &[("kind", T), ("title", T), ("body", T), ("ref_id", I), ("project_id", I)]),
];

const SCHEMA_STEPS: &[&str] = &[
    "0001_phase1_core",
    "0002_phase2_issues",
    "0003_phase3_time_wiki",
    "0004_user_locale",
    "0005_phase4_kanban_pulls",
    "0006_ai_settings",
    "0007_plugins",
    "0008_omoikane_phase_d",
    "0009_leftover_features",
    "0010_themes",
    "0011_knowledge_base",
    "0012_holidays",
    "0013_daily_memos",
];

fn cols_of(table: &str) -> &'static [(&'static str, ColType)] {
    TABLES.iter().find(|(n, _)| *n == table).map(|(_, c)| *c).unwrap_or(&[])
}

fn col_names(table: &str) -> Vec<&'static str> {
    cols_of(table).iter().map(|(n, _)| *n).collect()
}

/// Build a positional value vector for `table` from named pairs
/// (missing columns become Null, as Omoikane accepts Null anywhere).
fn vals(table: &str, pairs: &[(&str, Value)]) -> Vec<Value> {
    col_names(table)
        .iter()
        .map(|name| {
            pairs
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
                .unwrap_or(Value::Null)
        })
        .collect()
}

/// The importer's write/read surface over Omoikane.
///
/// Two implementations exist: `Db` (direct — every mutation is its own
/// journal append + fsync) and `omoikane::Batch` (staged — a whole
/// group of mutations is appended together with a single fsync and
/// applied atomically on commit).  The importer runs its bulk work
/// (the users.json pass, each project, the KB-global import and the
/// work_time tail) inside `Db::batch`, so importing N rows costs a
/// handful of fsyncs instead of one per row, while Omoikane's own
/// durability defaults are untouched: a batch either commits whole
/// (begin/commit records + one fsync) or, on crash or error, is
/// discarded whole.
trait Store {
    fn insert(&mut self, table: &str, values: Vec<Value>) -> Result<i64, String>;
    fn scan(&mut self, table: &str) -> Result<Vec<Row>, String>;
    fn update_partial(&mut self, table: &str, rowid: u64, patch: &Patch) -> Result<bool, String>;
    fn delete(&mut self, table: &str, rowid: u64) -> Result<bool, String>;
}

impl Store for Db {
    fn insert(&mut self, table: &str, values: Vec<Value>) -> Result<i64, String> {
        Db::insert(self, table, values, "{}")
            .map(|id| id as i64)
            .map_err(|e| e.to_string())
    }
    fn scan(&mut self, table: &str) -> Result<Vec<Row>, String> {
        Db::scan(self, table).map_err(|e| e.to_string())
    }
    fn update_partial(&mut self, table: &str, rowid: u64, patch: &Patch) -> Result<bool, String> {
        Db::update_partial(self, table, rowid, patch).map_err(|e| e.to_string())
    }
    fn delete(&mut self, table: &str, rowid: u64) -> Result<bool, String> {
        Db::delete(self, table, rowid).map_err(|e| e.to_string())
    }
}

impl Store for omoikane::Batch<'_> {
    fn insert(&mut self, table: &str, values: Vec<Value>) -> Result<i64, String> {
        omoikane::Batch::insert(self, table, values, "{}")
            .map(|id| id as i64)
            .map_err(|e| e.to_string())
    }
    fn scan(&mut self, table: &str) -> Result<Vec<Row>, String> {
        omoikane::Batch::scan(self, table).map_err(|e| e.to_string())
    }
    fn update_partial(&mut self, table: &str, rowid: u64, patch: &Patch) -> Result<bool, String> {
        omoikane::Batch::update_partial(self, table, rowid, patch).map_err(|e| e.to_string())
    }
    fn delete(&mut self, table: &str, rowid: u64) -> Result<bool, String> {
        omoikane::Batch::delete(self, table, rowid).map_err(|e| e.to_string())
    }
}

fn del<S: Store + ?Sized>(db: &mut S, table: &str, rowid: i64) -> Result<(), String> {
    db.delete(table, rowid as u64)
        .map(|_| ())
        .map_err(|e| format!("delete from {table} {rowid}: {e}"))
}

fn ins<S: Store + ?Sized>(db: &mut S, table: &str, pairs: &[(&str, Value)]) -> Result<i64, String> {
    db.insert(table, vals(table, pairs))
        .map_err(|e| format!("insert into {table}: {e}"))
}

fn cell(row: &Row, table: &str, name: &str) -> Value {
    let idx = col_names(table).iter().position(|n| *n == name).unwrap_or(usize::MAX);
    row.values.get(idx).cloned().unwrap_or(Value::Null)
}

fn cell_text(row: &Row, table: &str, name: &str) -> String {
    match cell(row, table, name) {
        Value::Text(s) => s,
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Bool(b) => {
            if b {
                "1".into()
            } else {
                "0".into()
            }
        }
        _ => String::new(),
    }
}

fn cell_int(row: &Row, table: &str, name: &str) -> Option<i64> {
    match cell(row, table, name) {
        Value::Int(i) => Some(i),
        Value::Float(f) => Some(f as i64),
        Value::Bool(b) => Some(if b { 1 } else { 0 }),
        Value::Text(s) => s.parse().ok(),
        _ => None,
    }
}

fn vi(v: i64) -> Value {
    Value::Int(v)
}
fn vt(v: &str) -> Value {
    Value::Text(v.to_string())
}
fn vf(v: f64) -> Value {
    Value::Float(v)
}
fn voi(v: Option<i64>) -> Value {
    v.map(Value::Int).unwrap_or(Value::Null)
}
fn vot(v: Option<&str>) -> Value {
    v.map(|s| Value::Text(s.to_string())).unwrap_or(Value::Null)
}
fn vof(v: Option<f64>) -> Value {
    v.map(Value::Float).unwrap_or(Value::Null)
}

// ===========================================================================
// Mapping configuration (defaults embedded from migration/mapping.default.json,
// user file overlaid key by key)
// ===========================================================================

#[derive(Default)]
struct Mapping {
    trackers: HashMap<String, String>,
    statuses: HashMap<String, String>,
    priorities: HashMap<String, i64>,
    roles: HashMap<String, String>,
    activities: HashMap<String, String>,
    default_tracker: String,
    default_status: String,
    default_role: String,
    default_activity: String,
}

impl Mapping {
    fn load(user_file: Option<&Path>) -> Result<Mapping, String> {
        let default_text = include_str!("../../../migration/mapping.default.json");
        let base = JsonParser::parse(default_text).map_err(|e| format!("embedded mapping: {e}"))?;
        let mut mapping = Mapping::from_json(&base);
        if let Some(path) = user_file {
            let overlay = load_json_file(path)?;
            mapping.overlay(&overlay);
        }
        Ok(mapping)
    }

    fn from_json(doc: &J) -> Mapping {
        let mut m = Mapping {
            default_tracker: "タスク".into(),
            default_status: "新規".into(),
            default_role: "developer".into(),
            default_activity: "その他".into(),
            ..Default::default()
        };
        m.overlay(doc);
        m
    }

    fn overlay(&mut self, doc: &J) {
        let str_map = |doc: &J, key: &str, into: &mut HashMap<String, String>| {
            if let Some(J::Obj(pairs)) = doc.get(key) {
                for (k, v) in pairs {
                    if let Some(s) = v.as_str() {
                        into.insert(k.clone(), s.to_string());
                    }
                }
            }
        };
        str_map(doc, "trackers", &mut self.trackers);
        str_map(doc, "statuses", &mut self.statuses);
        str_map(doc, "roles", &mut self.roles);
        str_map(doc, "activities", &mut self.activities);
        if let Some(J::Obj(pairs)) = doc.get("priorities") {
            for (k, v) in pairs {
                if let Some(n) = v.as_i64() {
                    self.priorities.insert(k.clone(), n);
                }
            }
        }
        if let Some(s) = doc.get("default_tracker").and_then(|v| v.as_str()) {
            self.default_tracker = s.to_string();
        }
        if let Some(s) = doc.get("default_status").and_then(|v| v.as_str()) {
            self.default_status = s.to_string();
        }
        if let Some(s) = doc.get("default_role").and_then(|v| v.as_str()) {
            self.default_role = s.to_string();
        }
        if let Some(s) = doc.get("default_activity").and_then(|v| v.as_str()) {
            self.default_activity = s.to_string();
        }
    }

    fn tracker(&self, source: Option<&str>) -> String {
        source
            .and_then(|s| self.trackers.get(s).cloned())
            .unwrap_or_else(|| self.default_tracker.clone())
    }
    fn status(&self, source: &str) -> String {
        self.statuses
            .get(source)
            .cloned()
            .unwrap_or_else(|| self.default_status.clone())
    }
    fn priority(&self, source: Option<&str>, labels: &[String]) -> i64 {
        if let Some(name) = source {
            if let Some(p) = self.priorities.get(name) {
                return (*p).clamp(1, 4);
            }
        }
        for label in labels {
            if let Some(p) = self.priorities.get(label) {
                return (*p).clamp(1, 4);
            }
        }
        2
    }
    fn tracker_from_labels(&self, labels: &[String]) -> Option<String> {
        for label in labels {
            if let Some(t) = self.trackers.get(label) {
                return Some(t.clone());
            }
        }
        None
    }
    fn role(&self, source: &str) -> String {
        self.roles
            .get(source)
            .cloned()
            .unwrap_or_else(|| self.default_role.clone())
    }
    fn activity(&self, source: Option<&str>) -> String {
        const KNOWN: &[&str] = &["設計", "開発", "レビュー", "調査", "その他"];
        match source {
            Some(name) if KNOWN.contains(&name) => name.to_string(),
            Some(name) => self
                .activities
                .get(name)
                .cloned()
                .unwrap_or_else(|| self.default_activity.clone()),
            None => self.default_activity.clone(),
        }
    }
}

// ===========================================================================
// Server lock (mirrors okuninushi::backup lock_state semantics)
// ===========================================================================

enum LockState {
    Absent,
    Live(i64),
    Stale,
    Unverifiable,
}

fn lock_state(data_dir: &Path) -> LockState {
    let path = data_dir.join("okuninushi.lock");
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LockState::Absent,
        Err(_) => return LockState::Unverifiable,
    };
    let pid: i64 = match content.lines().next().and_then(|l| l.trim().parse().ok()) {
        Some(p) => p,
        None => return LockState::Unverifiable,
    };
    if Path::new(&format!("/proc/{pid}")).exists() {
        LockState::Live(pid)
    } else if Path::new("/proc").exists() {
        LockState::Stale
    } else {
        LockState::Unverifiable
    }
}

// ===========================================================================
// Passwords (never migrated; random per created user)
// ===========================================================================

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut buf).is_ok() {
            return buf;
        }
    }
    // Last resort (never expected on the supported Linux hosts): seed
    // from the clock and pid so the tool still functions.
    let seed = now_unix() as u64 ^ (std::process::id() as u64) << 32;
    for (i, b) in buf.iter_mut().enumerate() {
        *b = (seed.wrapping_mul(6364136223846793005).wrapping_add(i as u64 * 97) >> 33) as u8;
    }
    buf
}

fn hash_password(password: &str) -> String {
    let salt_bytes = random_bytes::<16>();
    let salt = SaltString::encode_b64(&salt_bytes).expect("salt encoding");
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .expect("argon2 hashing")
        .to_string()
}

fn random_password() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";
    let bytes = random_bytes::<20>();
    bytes
        .iter()
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect()
}

// ===========================================================================
// User resolution
// ===========================================================================

struct CreatedUser {
    login: String,
    password: String,
    source_id: Option<i64>,
    email: Option<String>,
}

struct Users {
    by_login: HashMap<String, i64>,
    by_source_id: HashMap<i64, i64>,
    created: Vec<CreatedUser>,
    source_kind: String,
}

impl Users {
    fn load(db: &Db, source_kind: &str) -> Result<Users, String> {
        let mut by_login = HashMap::new();
        for row in db.scan("users").map_err(|e| format!("scan users: {e}"))? {
            by_login.insert(cell_text(&row, "users", "login"), row.rowid as i64);
        }
        Ok(Users {
            by_login,
            by_source_id: HashMap::new(),
            created: Vec::new(),
            source_kind: source_kind.to_string(),
        })
    }

    /// Resolve an intermediate user reference ({id, login, name}) to an
    /// Okuninushi user id, creating the account (random password) if needed.
    /// References without any usable login get a placeholder login
    /// derived from the source id.
    fn ensure(&mut self, db: &mut (dyn Store + '_), user_ref: Option<&J>, email: Option<&str>) -> Option<i64> {
        let user_ref = user_ref?;
        if user_ref.is_null() {
            return None;
        }
        let source_id = user_ref.get("id").and_then(|v| v.as_i64());
        if let Some(sid) = source_id {
            if let Some(id) = self.by_source_id.get(&sid) {
                return Some(*id);
            }
        }
        let raw_login = user_ref.get("login").and_then(|v| v.as_str()).unwrap_or("");
        let login = if valid_slug(raw_login) && !RESERVED_KEYS.contains(&raw_login) {
            raw_login.to_string()
        } else if !raw_login.trim().is_empty() {
            sanitise_slug(raw_login, "-imported")
        } else if let Some(sid) = source_id {
            format!("imported-{}-{}", self.source_kind, sid)
        } else {
            return None;
        };
        if let Some(id) = self.by_login.get(&login) {
            if let Some(sid) = source_id {
                self.by_source_id.insert(sid, *id);
            }
            return Some(*id);
        }
        let display = user_ref
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&login)
            .to_string();
        let password = random_password();
        let hash = hash_password(&password);
        match ins(
            db,
            "users",
            &[
                ("login", vt(&login)),
                ("display_name", vt(&display)),
                ("password_hash", vt(&hash)),
                ("is_admin", vi(0)),
                ("is_ai", vi(0)),
                ("created_at", vi(now_unix())),
                ("locale", vt("ja")),
            ],
        ) {
            Ok(id) => {
                self.by_login.insert(login.clone(), id);
                if let Some(sid) = source_id {
                    self.by_source_id.insert(sid, id);
                }
                // Forced password change:
                // when the target instance has the site setting
                // `force_password_change` on, a user created here
                // with a generated initial password is flagged so
                // its first WEB login must replace it. The flag is
                // web-only in okuninushi, so API / git access with
                // the initial password keeps working. Best-effort:
                // a flags table missing from an old target DB must
                // not fail the import (okuninushi creates it on
                // boot; the flag is then simply absent).
                if let Ok(rows) = db.scan("site_settings") {
                    let enforced = rows.iter().any(|r| {
                        cell_text(r, "site_settings", "key") == "force_password_change"
                            && cell_text(r, "site_settings", "value") == "1"
                    });
                    if enforced {
                        let _ = ins(
                            db,
                            "user_password_flags",
                            &[("user_id", vi(id)), ("must_change", vi(1))],
                        );
                    }
                }
                self.created.push(CreatedUser {
                    login,
                    password,
                    source_id,
                    email: email.map(|s| s.to_string()),
                });
                Some(id)
            }
            Err(_) => {
                // Lost a race with an identical login: reuse the row.
                if let Some(id) = self.by_login.get(&login) {
                    return Some(*id);
                }
                None
            }
        }
    }
}

// ===========================================================================
// Workflow (trackers / statuses), seeded exactly like okuninushi::db
// ===========================================================================

/// The standard status-transition set: the same ten pairs that
/// okuninushi::db::seed_workflow seeds for the built-in trackers.
/// Every tracker the import creates (or finds without any transitions)
/// receives this set, so imported issues can always move through the
/// normal lifecycle; the workflow admin can tighten them afterwards.
///
/// The definition itself lives in okuninushi/src/workflow_def.rs —
/// the ONE shared definition — and is included textually here,
/// because this tool is a standalone workspace and cannot depend
/// on the okuninushi crate. Do not copy the pairs into this file.
include!("../../../okuninushi/src/workflow_def.rs");

struct Workflow {
    trackers: HashMap<String, i64>,
    statuses: HashMap<String, (i64, bool)>, // name -> (id, is_closed)
}

impl Workflow {
    fn load_or_seed(db: &mut (dyn Store + '_)) -> Result<Workflow, String> {
        let mut wf = Workflow {
            trackers: HashMap::new(),
            statuses: HashMap::new(),
        };
        wf.reload(db)?;
        if wf.trackers.is_empty() {
            for (name, pos) in [("バグ", 1), ("機能追加", 2), ("タスク", 3), ("サポート", 4)] {
                ins(db, "trackers", &[("name", vt(name)), ("position", vi(pos))])?;
            }
        }
        if wf.statuses.is_empty() {
            for (name, closed, pos) in [
                ("新規", 0, 1),
                ("進行中", 0, 2),
                ("レビュー中", 0, 3),
                ("完了", 1, 4),
                ("却下", 1, 5),
            ] {
                ins(
                    db,
                    "issue_statuses",
                    &[("name", vt(name)), ("is_closed", vi(closed)), ("position", vi(pos))],
                )?;
            }
        }
        wf.reload(db)?;
        if db
            .scan("status_transitions")
            .map_err(|e| format!("scan transitions: {e}"))?
            .is_empty()
        {
            let tracker_ids: Vec<i64> = wf.trackers.values().copied().collect();
            for tracker_id in tracker_ids {
                wf.ensure_transitions(db, tracker_id)?;
            }
        }
        // Rescue pass: a tracker that already exists but has no
        // transitions at all (created by an import before tracker
        // creation added them) receives the standard set, so its
        // issues are not stuck in their initial status.  Trackers
        // with any transitions of their own are left untouched, so
        // re-running an import never overrides a workflow the admin
        // customised.
        let tracker_ids: Vec<i64> = wf.trackers.values().copied().collect();
        for tracker_id in tracker_ids {
            if wf.transition_count(db, tracker_id)? == 0 {
                wf.ensure_transitions(db, tracker_id)?;
            }
        }
        wf.ensure_status_connectivity(db)?;
        Ok(wf)
    }

    /// Rescue pass: a status that
    /// has no transitions at all for a tracker — neither in nor
    /// out — can never be reached or left by that tracker's issues.
    /// It arises when the status was created before the tracker:
    /// `status_id` connects a new status to the trackers known at
    /// its own creation time only. Mirror that model here: connect
    /// a fully disconnected (tracker, status) pair bidirectionally
    /// to every other status. Partially connected statuses are the
    /// workflow admin's business and are left untouched; the pass
    /// is idempotent, so re-running an import changes nothing once
    /// every status is connected.
    fn ensure_status_connectivity(&self, db: &mut (dyn Store + '_)) -> Result<(), String> {
        for tracker_id in self.trackers.values().copied().collect::<Vec<_>>() {
            self.connect_disconnected_statuses(db, tracker_id)?;
        }
        Ok(())
    }

    /// Connect every status that has no transition at all for
    /// `tracker_id` (neither in nor out) bidirectionally to every
    /// other status — the same treatment `status_id` gives a status
    /// it creates. Called from the load_or_seed rescue pass (for
    /// leftovers of earlier runs) and from `tracker_id` itself (for
    /// statuses created earlier in THIS run, before the tracker
    /// existed). Idempotent: connected statuses are skipped.
    fn connect_disconnected_statuses(
        &self,
        db: &mut (dyn Store + '_),
        tracker_id: i64,
    ) -> Result<(), String> {
        let rows = db
            .scan("status_transitions")
            .map_err(|e| format!("scan transitions: {e}"))?;
        let mut pairs: std::collections::HashSet<(i64, i64)> = std::collections::HashSet::new();
        let mut involved: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for r in &rows {
            if cell_int(r, "status_transitions", "tracker_id") != Some(tracker_id) {
                continue;
            }
            if let (Some(f), Some(to)) = (
                cell_int(r, "status_transitions", "from_status_id"),
                cell_int(r, "status_transitions", "to_status_id"),
            ) {
                pairs.insert((f, to));
                involved.insert(f);
                involved.insert(to);
            }
        }
        let status_ids: Vec<i64> = self.statuses.values().map(|(id, _)| *id).collect();
        for sid in &status_ids {
            if involved.contains(sid) {
                continue;
            }
            for other in &status_ids {
                if other == sid {
                    continue;
                }
                for (from, to) in [(*other, *sid), (*sid, *other)] {
                    if pairs.insert((from, to)) {
                        ins(
                            db,
                            "status_transitions",
                            &[
                                ("tracker_id", vi(tracker_id)),
                                ("from_status_id", vi(from)),
                                ("to_status_id", vi(to)),
                            ],
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// How many transitions one tracker currently has.
    fn transition_count(
        &self,
        db: &mut (dyn Store + '_),
        tracker_id: i64,
    ) -> Result<usize, String> {
        Ok(db
            .scan("status_transitions")
            .map_err(|e| format!("scan transitions: {e}"))?
            .iter()
            .filter(|r| cell_int(r, "status_transitions", "tracker_id") == Some(tracker_id))
            .count())
    }

    /// Give one tracker the standard transition set
    /// (STANDARD_TRANSITIONS), resolving status names against the
    /// statuses known in the target.  Pairs that already exist, and
    /// pairs whose status names are absent from the target, are
    /// skipped, so the call is idempotent and safe to repeat.
    fn ensure_transitions(
        &self,
        db: &mut (dyn Store + '_),
        tracker_id: i64,
    ) -> Result<(), String> {
        let mut existing: Vec<(i64, i64)> = Vec::new();
        for r in db
            .scan("status_transitions")
            .map_err(|e| format!("scan transitions: {e}"))?
        {
            if cell_int(&r, "status_transitions", "tracker_id") == Some(tracker_id) {
                if let (Some(f), Some(t)) = (
                    cell_int(&r, "status_transitions", "from_status_id"),
                    cell_int(&r, "status_transitions", "to_status_id"),
                ) {
                    existing.push((f, t));
                }
            }
        }
        for (from, to) in STANDARD_TRANSITIONS {
            let (Some(&(from_id, _)), Some(&(to_id, _))) =
                (self.statuses.get(from), self.statuses.get(to))
            else {
                continue;
            };
            if existing.contains(&(from_id, to_id)) {
                continue;
            }
            ins(
                db,
                "status_transitions",
                &[
                    ("tracker_id", vi(tracker_id)),
                    ("from_status_id", vi(from_id)),
                    ("to_status_id", vi(to_id)),
                ],
            )?;
            existing.push((from_id, to_id));
        }
        Ok(())
    }

    fn reload(&mut self, db: &mut (dyn Store + '_)) -> Result<(), String> {
        self.trackers.clear();
        self.statuses.clear();
        for row in db.scan("trackers").map_err(|e| format!("scan trackers: {e}"))? {
            self.trackers.insert(cell_text(&row, "trackers", "name"), row.rowid as i64);
        }
        for row in db
            .scan("issue_statuses")
            .map_err(|e| format!("scan statuses: {e}"))?
        {
            let closed = cell_int(&row, "issue_statuses", "is_closed").unwrap_or(0) != 0;
            self.statuses.insert(
                cell_text(&row, "issue_statuses", "name"),
                (row.rowid as i64, closed),
            );
        }
        Ok(())
    }

    fn tracker_id(&mut self, db: &mut (dyn Store + '_), name: &str) -> Result<i64, String> {
        if let Some(id) = self.trackers.get(name) {
            return Ok(*id);
        }
        let pos = self.trackers.len() as i64 + 1;
        let id = ins(db, "trackers", &[("name", vt(name)), ("position", vi(pos))])?;
        self.trackers.insert(name.to_string(), id);
        // A tracker created by the import must be usable immediately:
        // give it the standard transition set, like the seed does for
        // the built-in trackers.  Without any transitions the web UI
        // and API reject every status change on its issues ("status
        // transition not allowed by workflow").
        self.ensure_transitions(db, id)?;
        // Statuses created earlier in this run (before this tracker
        // existed) are not in the standard set; connect any that are
        // still fully disconnected for this tracker.
        self.connect_disconnected_statuses(db, id)?;
        Ok(id)
    }

    /// Resolve a status by target name, creating it when missing.  A
    /// created status gets permissive transitions (every status can
    /// move to and from it, for every tracker) so imported issues are
    /// never stuck; the workflow admin can tighten them afterwards.
    fn status_id(&mut self, db: &mut (dyn Store + '_), name: &str, closed_hint: bool) -> Result<i64, String> {
        if let Some((id, _)) = self.statuses.get(name) {
            return Ok(*id);
        }
        let pos = self.statuses.len() as i64 + 1;
        let id = ins(
            db,
            "issue_statuses",
            &[
                ("name", vt(name)),
                ("is_closed", vi(if closed_hint { 1 } else { 0 })),
                ("position", vi(pos)),
            ],
        )?;
        self.statuses.insert(name.to_string(), (id, closed_hint));
        let others: Vec<i64> = self
            .statuses
            .values()
            .map(|(sid, _)| *sid)
            .filter(|sid| *sid != id)
            .collect();
        let tracker_ids: Vec<i64> = self.trackers.values().copied().collect();
        for tracker_id in tracker_ids {
            for other in &others {
                ins(
                    db,
                    "status_transitions",
                    &[
                        ("tracker_id", vi(tracker_id)),
                        ("from_status_id", vi(*other)),
                        ("to_status_id", vi(id)),
                    ],
                )?;
                ins(
                    db,
                    "status_transitions",
                    &[
                        ("tracker_id", vi(tracker_id)),
                        ("from_status_id", vi(id)),
                        ("to_status_id", vi(*other)),
                    ],
                )?;
            }
        }
        Ok(id)
    }
}

// ===========================================================================
// git helpers (branch checks against a placed mirror)
// ===========================================================================

fn git_branch_exists(repo_dir: &Path, branch: &str) -> bool {
    std::process::Command::new("git")
        .arg(format!("--git-dir={}", repo_dir.display()))
        .args(["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn git_default_branch(repo_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(repo_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref: refs/heads/") {
        return Some(reference.trim().to_string());
    }
    // Detached HEAD: fall back to a well-known branch that exists.
    for candidate in ["main", "master"] {
        if git_branch_exists(repo_dir, candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("read dir entry: {e}"))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ty = entry.file_type().map_err(|e| format!("file type: {e}"))?;
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to).map_err(|e| format!("copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

// ===========================================================================
// Schema bootstrap
// ===========================================================================

fn ensure_schema(db: &Db) -> Result<(), String> {
    let existing: HashSet<String> = db.table_names().into_iter().collect();
    for (name, cols) in TABLES {
        if !existing.contains(*name) {
            let columns = cols
                .iter()
                .map(|(n, ty)| Column::new(*n, *ty))
                .collect::<Vec<_>>();
            db.create_table(name, columns)
                .map_err(|e| format!("create table {name}: {e}"))?;
        }
    }
    let recorded: HashSet<String> = db
        .scan("schema_meta")
        .map_err(|e| format!("scan schema_meta: {e}"))?
        .iter()
        .map(|r| cell_text(r, "schema_meta", "name"))
        .collect();
    for step in SCHEMA_STEPS {
        if !recorded.contains(*step) {
            // Direct Db insert: ensure_schema runs outside any batch
            // (it also creates tables, which the batch API excludes).
            db.insert(
                "schema_meta",
                vals("schema_meta", &[("name", vt(step)), ("applied_at", vi(now_unix()))]),
                "{}",
            )
            .map_err(|e| format!("insert into schema_meta: {e}"))?;
        }
    }
    Ok(())
}

// ===========================================================================
// Knowledge-base import (DESIGN.md section 6 contract)
// ===========================================================================

fn kb_body(summary: Option<&str>, content: Option<&str>) -> String {
    let summary = summary.unwrap_or("").trim();
    let content = content.unwrap_or("");
    if summary.is_empty() {
        content.to_string()
    } else if content.is_empty() {
        summary.to_string()
    } else {
        format!("{summary}\n\n{content}")
    }
}

/// Import one kb.json payload into a project's KB tables.
///
/// Rules (DESIGN.md section 6): categories are recreated with their
/// hierarchy, never creating a same-name sibling (an existing sibling
/// category with the same name is reused and counted as merged);
/// position is the creation order within each sibling group (the
/// source nested-set `lft` order when available).  Article titles are
/// unique per project: collisions get the source article id appended.
/// Versions are renumbered 1..N oldest first and current_version = N.
/// A search_docs row (kind "kb") is written per article: the boot-time
/// backfill only runs when search_docs is completely empty, which is
/// not the case after a migration import (issues/wiki write docs too).
#[allow(clippy::too_many_arguments)]
fn import_kb(
    db: &mut (dyn Store + '_),
    ctx: &mut Ctx,
    project_id: i64,
    owner_id: i64,
    project_created: i64,
    kb_doc: &J,
    append_only: bool,
) -> Result<J, String> {
    let empty: Vec<J> = Vec::new();
    let categories = kb_doc
        .get("categories")
        .and_then(|v| v.as_arr())
        .unwrap_or(&empty)
        .clone();
    let articles = kb_doc
        .get("articles")
        .and_then(|v| v.as_arr())
        .unwrap_or(&empty)
        .clone();

    // ---- categories ---------------------------------------------------
    // Existing categories of this project, for sibling-collision reuse.
    let mut sibling_map: HashMap<(Option<i64>, String), i64> = HashMap::new();
    let mut sibling_counts: HashMap<Option<i64>, i64> = HashMap::new();
    for row in db
        .scan("kb_categories")
        .map_err(|e| format!("scan kb_categories: {e}"))?
    {
        if cell_int(&row, "kb_categories", "project_id") != Some(project_id) {
            continue;
        }
        let parent = cell_int(&row, "kb_categories", "parent_id");
        let name = cell_text(&row, "kb_categories", "name");
        sibling_map.insert((parent, name), row.rowid as i64);
        *sibling_counts.entry(parent).or_insert(0) += 1;
    }
    // Creation order: parents before children (depth), siblings in
    // nested-set order (lft), then creation time, then title.
    let by_id: HashMap<i64, &J> = categories
        .iter()
        .filter_map(|c| c.get("id").and_then(|v| v.as_i64()).map(|id| (id, c)))
        .collect();
    let depth_of = |start: &J| -> i64 {
        let mut depth = 0;
        let mut current = start;
        let mut guard = 0;
        while let Some(parent_id) = current.get("parent_id").and_then(|v| v.as_i64()) {
            guard += 1;
            if guard > 1000 {
                break;
            }
            match by_id.get(&parent_id) {
                Some(parent) => {
                    depth += 1;
                    current = parent;
                }
                None => break,
            }
        }
        depth
    };
    let mut ordered: Vec<&J> = categories.iter().collect();
    ordered.sort_by(|a, b| {
        depth_of(a)
            .cmp(&depth_of(b))
            .then(
                a.get("lft")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(i64::MAX)
                    .cmp(&b.get("lft").and_then(|v| v.as_i64()).unwrap_or(i64::MAX)),
            )
            .then(a.str_or("created_at", "").cmp(&b.str_or("created_at", "")))
            .then(a.str_or("title", "").cmp(&b.str_or("title", "")))
    });
    let mut cat_map: HashMap<i64, i64> = HashMap::new();
    let (mut n_categories, mut n_merged) = (0i64, 0i64);
    for cat in ordered {
        let Some(source_id) = cat.get("id").and_then(|v| v.as_i64()) else {
            continue;
        };
        let target_parent = cat
            .get("parent_id")
            .and_then(|v| v.as_i64())
            .and_then(|pid| cat_map.get(&pid).copied());
        if cat.get("parent_id").and_then(|v| v.as_i64()).is_some() && target_parent.is_none() {
            ctx.warnings.push(format!(
                "KB category {source_id}: parent not imported; placed at top level"
            ));
        }
        let name = {
            let raw = cat.str_or("title", "");
            if raw.trim().is_empty() {
                format!("category-{source_id}")
            } else {
                raw
            }
        };
        if let Some(existing) = sibling_map.get(&(target_parent, name.clone())) {
            cat_map.insert(source_id, *existing);
            n_merged += 1;
            continue;
        }
        let position = sibling_counts.get(&target_parent).copied().unwrap_or(0) + 1;
        sibling_counts.insert(target_parent, position);
        let created = iso_or(jstr(cat, "created_at").as_deref(), project_created);
        let rowid = ins(
            db,
            "kb_categories",
            &[
                ("project_id", vi(project_id)),
                ("name", vt(&name)),
                ("description", vt(&cat.str_or("description", ""))),
                ("parent_id", voi(target_parent)),
                ("position", vi(position)),
                ("created_by", vi(owner_id)),
                ("created_at", vi(created)),
                ("updated_at", vi(iso_or(jstr(cat, "updated_at").as_deref(), created))),
            ],
        )?;
        sibling_map.insert((target_parent, name), rowid);
        cat_map.insert(source_id, rowid);
        n_categories += 1;
    }

    // ---- articles --------------------------------------------------------
    let mut titles: HashSet<String> = db
        .scan("kb_articles")
        .map_err(|e| format!("scan kb_articles: {e}"))?
        .iter()
        .filter(|r| cell_int(r, "kb_articles", "project_id") == Some(project_id))
        .map(|r| cell_text(r, "kb_articles", "title"))
        .collect();
    let (mut n_articles, mut n_versions, mut n_renamed, mut n_articles_existing) =
        (0i64, 0i64, 0i64, 0i64);
    for article in &articles {
        let source_id = article.get("id").and_then(|v| v.as_i64());
        let raw_title = article.str_or("title", "");
        let mut title = if raw_title.trim().is_empty() {
            "無題の記事".to_string()
        } else {
            raw_title.clone()
        };
        // Append-only runs: an article whose title is
        // already stored is left untouched instead of being imported
        // again under a disambiguated title.
        if append_only && titles.contains(&title) {
            n_articles_existing += 1;
            continue;
        }
        if titles.contains(&title) {
            let base = match source_id {
                Some(sid) => format!("{title} (元記事ID: {sid})"),
                None => title.clone(),
            };
            let mut candidate = base.clone();
            let mut n = 2;
            while titles.contains(&candidate) {
                candidate = format!("{base} ({n})");
                n += 1;
            }
            title = candidate;
            n_renamed += 1;
        }
        titles.insert(title.clone());
        let category_id = article
            .get("category_id")
            .and_then(|v| v.as_i64())
            .and_then(|cid| cat_map.get(&cid).copied());

        // Normalise versions into (body, editor ref, comment, created).
        let mut versions: Vec<(String, Option<J>, String, Option<String>)> = Vec::new();
        let mut raw_versions: Vec<J> = article
            .get("versions")
            .and_then(|v| v.as_arr())
            .cloned()
            .unwrap_or_default();
        raw_versions.sort_by_key(|v| v.get("version").and_then(|n| n.as_i64()).unwrap_or(0));
        if raw_versions.is_empty() {
            versions.push((
                kb_body(
                    article.get("summary").and_then(|v| v.as_str()),
                    article.get("content").and_then(|v| v.as_str()),
                ),
                article
                    .get("updater")
                    .cloned()
                    .or_else(|| article.get("author").cloned()),
                article.str_or("version_comment", ""),
                jstr(article, "created_at"),
            ));
        } else {
            for v in &raw_versions {
                versions.push((
                    kb_body(
                        v.get("summary").and_then(|s| s.as_str()),
                        v.get("content").and_then(|s| s.as_str()),
                    ),
                    v.get("updater")
                        .cloned()
                        .or_else(|| v.get("author").cloned()),
                    v.str_or("comment", ""),
                    jstr(v, "created_at"),
                ));
            }
        }
        let article_author = ctx
            .users
            .ensure(db, article.get("author"), None)
            .or_else(|| {
                versions
                    .first()
                    .and_then(|(_, editor, _, _)| ctx.users.ensure(db, editor.as_ref(), None))
            })
            .unwrap_or(owner_id);
        let article_created = iso_or(
            jstr(article, "created_at").as_deref(),
            versions
                .first()
                .and_then(|(_, _, _, c)| c.as_deref())
                .and_then(parse_iso)
                .unwrap_or(project_created),
        );
        let article_updated = iso_or(
            jstr(article, "updated_at").as_deref(),
            versions
                .last()
                .and_then(|(_, _, _, c)| c.as_deref())
                .and_then(parse_iso)
                .unwrap_or(article_created),
        );
        let article_id = ins(
            db,
            "kb_articles",
            &[
                ("project_id", vi(project_id)),
                ("category_id", voi(category_id)),
                ("title", vt(&title)),
                ("current_version", vi(versions.len() as i64)),
                ("author_id", vi(article_author)),
                ("created_at", vi(article_created)),
                ("updated_at", vi(article_updated)),
            ],
        )?;
        let mut last_body = String::new();
        let mut last_created = article_created;
        for (idx, (body, editor, comment, created)) in versions.iter().enumerate() {
            let editor_id = ctx
                .users
                .ensure(db, editor.as_ref(), None)
                .unwrap_or(article_author);
            let v_created = iso_or(created.as_deref(), last_created);
            last_created = v_created;
            last_body = body.clone();
            ins(
                db,
                "kb_article_versions",
                &[
                    ("article_id", vi(article_id)),
                    ("version", vi(idx as i64 + 1)),
                    ("body", vt(body)),
                    ("author_id", vi(editor_id)),
                    ("comment", vt(comment)),
                    ("created_at", vi(v_created)),
                ],
            )?;
            n_versions += 1;
        }
        ins(
            db,
            "search_docs",
            &[
                ("kind", vt("kb")),
                ("title", vt(&title)),
                ("body", vt(&last_body)),
                ("ref_id", vi(article_id)),
                ("project_id", vi(project_id)),
            ],
        )?;
        n_articles += 1;
    }

    Ok(report_obj(vec![
        ("status", J::Str("imported".into())),
        ("categories", jnum(n_categories)),
        ("categories_merged", jnum(n_merged)),
        ("articles", jnum(n_articles)),
        ("articles_existing", jnum(n_articles_existing)),
        ("articles_renamed", jnum(n_renamed)),
        ("versions", jnum(n_versions)),
    ]))
}

// ===========================================================================
// Project import
// ===========================================================================

struct Ctx<'a> {
    users: Users,
    wf: Workflow,
    mapping: &'a Mapping,
    export_dir: &'a Path,
    data_dir: &'a Path,
    owner_override: Option<String>,
    warnings: Vec<String>,
    /// Sync propagation switches: existing-row updates and
    /// source-side deletions are propagated only when the
    /// operator explicitly enabled them for an incremental run.
    /// Both default to off, which keeps `--incremental` purely
    /// append-only.
    sync_updates: bool,
    sync_deletes: bool,
    /// The sync baseline a project import just produced, as
    /// (project key, state). The caller persists it ONLY after the
    /// project's batch has committed; on rollback it is dropped,
    /// so the file on disk always matches committed data.
    sync_pending: Option<(String, SyncState)>,
}

fn jstr(doc: &J, key: &str) -> Option<String> {
    doc.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

fn jdate(doc: &J, key: &str) -> Option<String> {
    let raw = jstr(doc, key)?;
    let date = raw.get(0..10)?;
    // Validate the shape YYYY-MM-DD via the ISO parser.
    if parse_iso(date).is_some() && date.len() == 10 {
        Some(date.to_string())
    } else {
        None
    }
}

fn report_obj(pairs: Vec<(&str, J)>) -> J {
    J::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn jnum(n: i64) -> J {
    J::Num(n as f64)
}

// ===========================================================================
// Sync baseline
//
// Update/delete propagation needs to tell "the source changed this
// row" apart from "someone edited this row locally after the
// import". Timestamps cannot do that (a local edit stamps the row
// with the local clock, unrelated to the source's clock), so the
// importer keeps a BASELINE: for every row it imported, the content
// hash of the row AS IMPORTED, keyed by the row's source identity
// (issue number, journal identity, wiki title, PR number...).
//
// The baseline lives OUTSIDE the database, in
// <data-dir>/migration-sync/<project-key>.json — an importer-owned
// sidecar file, so the on-disk database format does not change at
// all. It is (re)written after a project's import batch commits
// and discarded when the batch rolls back.
//
// A later sync run classifies each pre-existing row by comparing
// three hashes — baseline (as imported), target (current) and
// source (current export):
//   target == baseline, source != baseline -> only the source
//       moved: the update (or, when the row vanished from the
//       export, the deletion) is safe to propagate.
//   target != baseline, source != target   -> the row was edited
//       locally: NEVER overwritten or deleted; reported as a
//       conflict and skipped.
//   target == source                       -> both sides agree
//       (or both moved identically): adopt as the new baseline.
//   no baseline (imported before sync baselines) -> adopt when the two
//       sides already agree; when they differ the row is treated
//       as a conflict, because there is no way to tell which side
//       changed. The safe side always wins.
// ===========================================================================

/// FNV-1a 64-bit over the field list (unit-separator joined, an
/// explicit marker for absent values). Only ever compared for
/// equality within this tool, never persisted across formats.
fn sync_hash(fields: &[Option<String>]) -> String {
    let mut text = String::new();
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            text.push('\u{1f}');
        }
        match f {
            Some(s) => text.push_str(s),
            None => text.push('\u{0}'),
        }
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn some_str(s: &str) -> Option<String> {
    Some(s.to_string())
}
fn some_i64(n: i64) -> Option<String> {
    Some(n.to_string())
}
fn some_f64_bits(f: f64) -> Option<String> {
    Some(f.to_bits().to_string())
}

#[derive(Clone, Default)]
struct SyncEntry {
    dest_id: i64,
    hash: String,
}

/// (kind, source identity) -> what was imported. Kinds: "issue",
/// "journal", "time_entry", "wiki", "pull". Journal / time-entry
/// identities embed their issue's source number (see the import
/// code), so a whole subtree can be found from the issue's key.
#[derive(Clone, Default)]
struct SyncState {
    entries: HashMap<(String, String), SyncEntry>,
}

impl SyncState {
    fn get(&self, kind: &str, key: &str) -> Option<&SyncEntry> {
        self.entries.get(&(kind.to_string(), key.to_string()))
    }
    fn set(&mut self, kind: &str, key: &str, dest_id: i64, hash: String) {
        self.entries.insert(
            (kind.to_string(), key.to_string()),
            SyncEntry { dest_id, hash },
        );
    }
    fn remove(&mut self, kind: &str, key: &str) {
        self.entries.remove(&(kind.to_string(), key.to_string()));
    }
    /// Keys of one kind, sorted (deterministic processing order).
    fn keys_of(&self, kind: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .entries
            .keys()
            .filter(|(k, _)| k == kind)
            .map(|(_, key)| key.clone())
            .collect();
        out.sort();
        out
    }
}

fn sync_state_path(data_dir: &Path, key: &str) -> PathBuf {
    data_dir.join("migration-sync").join(format!("{key}.json"))
}

/// Load a project's baseline; a missing or unreadable file simply
/// means "no baseline" (the conflict rules then take the safe
/// side). Keys are valid slugs, so the file name cannot escape the
/// migration-sync directory.
fn load_sync_state(data_dir: &Path, key: &str) -> SyncState {
    let mut state = SyncState::default();
    let Some(doc) = load_json_opt(&sync_state_path(data_dir, key)) else {
        return state;
    };
    if let Some(items) = doc.get("entries").and_then(|v| v.as_arr()) {
        for item in items {
            let (Some(kind), Some(k), Some(dest), Some(hash)) = (
                item.get("kind").and_then(|v| v.as_str()),
                item.get("key").and_then(|v| v.as_str()),
                item.get("dest_id").and_then(|v| v.as_i64()),
                item.get("hash").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            state.set(kind, k, dest, hash.to_string());
        }
    }
    state
}

fn save_sync_state(data_dir: &Path, key: &str, state: &SyncState) -> Result<(), String> {
    let dir = data_dir.join("migration-sync");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let mut keys: Vec<&(String, String)> = state.entries.keys().collect();
    keys.sort();
    let items: Vec<J> = keys
        .iter()
        .map(|(kind, k)| {
            let e = &state.entries[&(kind.clone(), k.clone())];
            report_obj(vec![
                ("kind", J::Str(kind.clone())),
                ("key", J::Str(k.clone())),
                ("dest_id", jnum(e.dest_id)),
                ("hash", J::Str(e.hash.clone())),
            ])
        })
        .collect();
    let doc = report_obj(vec![
        ("format", jnum(1)),
        ("project", J::Str(key.to_string())),
        ("entries", J::Arr(items)),
    ]);
    let path = sync_state_path(data_dir, key);
    std::fs::write(&path, doc.to_json() + "\n")
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// One sync conflict for the report: a row the propagation skipped
/// because the target side no longer matches what was imported.
fn conflict_obj(kind: &str, key: &str, reason: &str) -> J {
    report_obj(vec![
        ("kind", J::Str(kind.to_string())),
        ("key", J::Str(key.to_string())),
        ("reason", J::Str(reason.to_string())),
    ])
}

const CONFLICT_LOCAL_EDIT: &str =
    "modified locally after the import; source change not applied";
const CONFLICT_LOCAL_EDIT_DELETE: &str =
    "modified locally after the import; source deletion not applied";
const CONFLICT_NO_BASELINE: &str =
    "no import baseline recorded for this row; cannot tell which side changed";

/// The mapped content of one issue — everything an update may
/// rewrite. The parent link is deliberately NOT part of the hash:
/// it is resolved in the second pass and applied separately (see
/// the import code), so a parent-only move never masquerades as a
/// content conflict.
struct IssueFields {
    tracker_id: i64,
    status_id: i64,
    subject: String,
    description: String,
    author_id: i64,
    assignee_id: Option<i64>,
    priority: i64,
    start_date: Option<String>,
    due_date: Option<String>,
    estimated_hours: Option<f64>,
    done_ratio: Option<i64>,
}

impl IssueFields {
    fn hash(&self) -> String {
        sync_hash(&[
            some_i64(self.tracker_id),
            some_i64(self.status_id),
            some_str(&self.subject),
            some_str(&self.description),
            some_i64(self.author_id),
            self.assignee_id.map(|n| n.to_string()),
            some_i64(self.priority),
            self.start_date.clone(),
            self.due_date.clone(),
            self.estimated_hours.map(|f| f.to_bits().to_string()),
            self.done_ratio.map(|n| n.to_string()),
        ])
    }
    fn from_row(row: &Row) -> IssueFields {
        let hours = match cell(row, "issues", "estimated_hours") {
            Value::Float(f) => Some(f),
            Value::Int(i) => Some(i as f64),
            _ => None,
        };
        let date = |name: &str| {
            let s = cell_text(row, "issues", name);
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        };
        IssueFields {
            tracker_id: cell_int(row, "issues", "tracker_id").unwrap_or(0),
            status_id: cell_int(row, "issues", "status_id").unwrap_or(0),
            subject: cell_text(row, "issues", "subject"),
            description: cell_text(row, "issues", "description"),
            author_id: cell_int(row, "issues", "author_id").unwrap_or(0),
            assignee_id: cell_int(row, "issues", "assignee_id"),
            priority: cell_int(row, "issues", "priority").unwrap_or(0),
            start_date: date("start_date"),
            due_date: date("due_date"),
            estimated_hours: hours,
            done_ratio: cell_int(row, "issues", "done_ratio"),
        }
    }
}

/// Rewrite (or drop) the search_docs row of one imported object,
/// keeping the full-text index in step with updates and deletions.
fn update_search_doc(
    db: &mut (dyn Store + '_),
    kind: &str,
    ref_id: i64,
    title: &str,
    body: &str,
) -> Result<(), String> {
    for row in db.scan("search_docs").map_err(|e| format!("scan search_docs: {e}"))? {
        if cell_text(&row, "search_docs", "kind") == kind
            && cell_int(&row, "search_docs", "ref_id") == Some(ref_id)
        {
            db.update_partial(
                "search_docs",
                row.rowid,
                &Patch::new().set("title", vt(title)).set("body", vt(body)),
            )
            .map_err(|e| format!("patch search doc: {e}"))?;
        }
    }
    Ok(())
}

fn delete_search_doc(
    db: &mut (dyn Store + '_),
    kind: &str,
    ref_id: i64,
) -> Result<(), String> {
    for row in db.scan("search_docs").map_err(|e| format!("scan search_docs: {e}"))? {
        if cell_text(&row, "search_docs", "kind") == kind
            && cell_int(&row, "search_docs", "ref_id") == Some(ref_id)
        {
            del(db, "search_docs", row.rowid as i64)?;
        }
    }
    Ok(())
}

fn journal_hash(comment: &str, details: &str) -> String {
    sync_hash(&[some_str(comment), some_str(details)])
}

fn time_hash(hours: f64, activity: &str, comment: &str) -> String {
    sync_hash(&[some_f64_bits(hours), some_str(activity), some_str(comment)])
}

/// Wiki content hash over the version list, oldest first; each
/// version contributes (body, author id, comment, created).
fn wiki_hash(parts: &[(String, i64, String, i64)]) -> String {
    let mut fields: Vec<Option<String>> = Vec::new();
    for (body, author, comment, created) in parts {
        fields.push(some_str(body));
        fields.push(some_i64(*author));
        fields.push(some_str(comment));
        fields.push(some_i64(*created));
    }
    sync_hash(&fields)
}

#[allow(clippy::too_many_arguments)]
fn pr_hash(
    source_branch: &str,
    target_branch: &str,
    title: &str,
    body: &str,
    status: &str,
    author_id: i64,
    merged_by: Option<i64>,
    merged_at: Option<i64>,
    merge_method: Option<&str>,
) -> String {
    sync_hash(&[
        some_str(source_branch),
        some_str(target_branch),
        some_str(title),
        some_str(body),
        some_str(status),
        some_i64(author_id),
        merged_by.map(|n| n.to_string()),
        merged_at.map(|n| n.to_string()),
        merge_method.map(|s| s.to_string()),
    ])
}

/// Resolve one source issue to the mapped target field set — the
/// ONE place where tracker/status/priority/user resolution happens
/// for an issue, shared by the insert path and the sync
/// comparison, so a hash taken at insert time always matches the
/// hash of the same source issue seen again later.
fn resolve_issue_fields(
    ctx: &mut Ctx,
    db: &mut (dyn Store + '_),
    issue: &J,
    owner_id: i64,
) -> Result<IssueFields, String> {
    let labels: Vec<String> = issue
        .get("labels")
        .and_then(|v| v.as_arr())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let tracker_name = match issue.get("tracker").and_then(|v| v.as_str()) {
        Some(t) => ctx.mapping.tracker(Some(t)),
        None => ctx
            .mapping
            .tracker_from_labels(&labels)
            .unwrap_or_else(|| ctx.mapping.default_tracker.clone()),
    };
    let tracker_id = ctx.wf.tracker_id(db, &tracker_name)?;
    let (status_name, status_closed) = match issue.get("status") {
        Some(s) => (
            s.str_or("name", ""),
            s.get("closed").and_then(|v| v.as_bool()).unwrap_or(false),
        ),
        None => (String::new(), false),
    };
    let target_status = ctx.mapping.status(&status_name);
    let status_id = ctx.wf.status_id(db, &target_status, status_closed)?;
    let priority = ctx
        .mapping
        .priority(issue.get("priority").and_then(|v| v.as_str()), &labels);
    let author_id = ctx
        .users
        .ensure(db, issue.get("author"), None)
        .unwrap_or(owner_id);
    let assignee_id = ctx.users.ensure(db, issue.get("assignee"), None);
    Ok(IssueFields {
        tracker_id,
        status_id,
        subject: issue.str_or("subject", ""),
        description: issue.str_or("description", ""),
        author_id,
        assignee_id,
        priority,
        start_date: jdate(issue, "start_date"),
        due_date: jdate(issue, "due_date"),
        estimated_hours: issue.get("estimated_hours").and_then(|v| v.as_f64()),
        done_ratio: issue
            .get("done_ratio")
            .and_then(|v| v.as_i64())
            .map(|r| r.clamp(0, 100)),
    })
}

/// How a project is imported. `Fresh` creates a new project;
/// `Incremental` merges the export into
/// the project that already exists under the same key, append-only:
/// new issues / PRs / wiki pages / KB articles are added and new
/// journals / time entries are appended to existing issues, but no
/// existing row is ever updated or deleted. Two opt-in flags
/// add propagation on top (`--sync-updates` /
/// `--sync-deletes`): with those flags, source-side changes and
/// deletions of existing rows are also applied — but only to
/// rows that still match the import baseline exactly; locally
/// edited rows are reported as conflicts and never touched
/// (see the sync baseline section above).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ImportMode {
    Fresh,
    Incremental,
    /// Merge into a project that already exists under a DIFFERENT
    /// key (named by --project-map), e.g. a Redmine project merged
    /// into the project an earlier GitLab / git import created.
    /// Append-only like Incremental, but an existing issue is
    /// recognised only through the baseline entries recorded for
    /// this source project (their keys carry a per-source prefix),
    /// never by number alone: numbers in the target may belong to
    /// issues from another source, and a colliding source issue is
    /// imported under a free number instead of having its journals
    /// and time entries attached to the unrelated issue.  Sync
    /// propagation is not applied in this mode.
    IntoExisting,
}

#[allow(clippy::too_many_arguments)]
fn import_project(db: &mut (dyn Store + '_), ctx: &mut Ctx, pdir: &Path, project_doc: &J, key: &str, source_key: &str, mode: ImportMode) -> Result<J, String> {
    let now = now_unix();
    // Baseline keys for a project merged in from another source
    // carry a per-source prefix, so they can never be mistaken for
    // the baseline of the project that was imported under the
    // target key itself (or of another source merged into it).
    // Issue / journal / time-entry identities are namespaced this
    // way; wiki titles and PR numbers keep their plain keys,
    // matching the identity the importer already uses for them
    // (title within the project, number within the repository).
    let baseline_prefix = if mode == ImportMode::IntoExisting {
        format!("mapped:{source_key}:")
    } else {
        String::new()
    };
    let issue_bkey = |n: i64| format!("{baseline_prefix}{n}");
    // In incremental mode the existing project row anchors
    // everything: its id, owner and creation time are reused and the
    // row itself is never rewritten.
    let existing: Option<(i64, i64, i64)> = if mode != ImportMode::Fresh {
        db.scan("projects")
            .map_err(|e| format!("scan projects: {e}"))?
            .iter()
            .find(|r| cell_text(r, "projects", "key") == key)
            .map(|r| {
                (
                    r.rowid as i64,
                    cell_int(r, "projects", "owner_id").unwrap_or(0),
                    cell_int(r, "projects", "created_at").unwrap_or(0),
                )
            })
    } else {
        None
    };
    let incremental = existing.is_some();
    // Sync baseline for this project: loaded for an
    // existing project, empty for a fresh one. It is updated in
    // memory throughout the import and handed to the caller at the
    // end (ctx.sync_pending), which persists it only after this
    // project's batch has committed.
    let mut sync_state = if existing.is_some() {
        load_sync_state(ctx.data_dir, key)
    } else {
        SyncState::default()
    };
    // Sync propagation compares against a baseline that assumes
    // one source per project; a merged-in project shares its target
    // with another source, so propagation stays off there even when
    // the flags were given (the merge itself is append-only, and
    // re-runs still deduplicate through the baseline and the
    // journal / time-entry fingerprints).
    let sync_on = existing.is_some()
        && mode != ImportMode::IntoExisting
        && (ctx.sync_updates || ctx.sync_deletes);
    if mode == ImportMode::IntoExisting && (ctx.sync_updates || ctx.sync_deletes) {
        ctx.warnings.push(format!(
            "project {key}: --sync-updates/--sync-deletes are not applied to a project merged in with --project-map; the merge is append-only"
        ));
    }
    let project_created = match existing {
        Some((_, _, created)) if created > 0 => created,
        _ => iso_or(jstr(project_doc, "created_at").as_deref(), now),
    };
    let members_doc = load_json_opt(&pdir.join("members.json")).unwrap_or(J::Arr(vec![]));
    let members = members_doc.as_arr().cloned().unwrap_or_default();

    // ---- owner -------------------------------------------------------
    // Incremental mode keeps the existing project's owner; the
    // resolution below only runs for a fresh project (or if the
    // stored owner id is somehow unusable).
    let mut owner_id: Option<i64> = existing
        .map(|(_, oid, _)| oid)
        .filter(|id| *id > 0);
    if owner_id.is_none() {
    if let Some(owner_ref) = project_doc.get("owner") {
        if !owner_ref.is_null() {
            owner_id = ctx.users.ensure(db, Some(owner_ref), None);
        }
    }
    if owner_id.is_none() {
        for m in &members {
            if ctx.mapping.role(&m.str_or("role", "")) == "admin" {
                owner_id = ctx.users.ensure(db, m.get("user"), None);
                if owner_id.is_some() {
                    break;
                }
            }
        }
    }
    if owner_id.is_none() {
        if let Some(login) = &ctx.owner_override {
            owner_id = ctx.users.by_login.get(login).copied();
        }
    }
    if owner_id.is_none() {
        for m in &members {
            owner_id = ctx.users.ensure(db, m.get("user"), None);
            if owner_id.is_some() {
                break;
            }
        }
    }
    }
    let owner_id = match owner_id {
        Some(id) => id,
        None => {
            return Ok(report_obj(vec![
                ("status", J::Str("skipped_error".into())),
                ("reason", J::Str("no owner could be resolved (no members, no --owner)".into())),
            ]));
        }
    };

    // ---- project row + members ---------------------------------------
    let project_id = match existing {
        Some((pid, _, _)) => pid,
        None => ins(
            db,
            "projects",
            &[
                ("key", vt(key)),
                ("name", vt(&project_doc.str_or("name", key))),
                ("description", vt(&project_doc.str_or("description", ""))),
                ("owner_id", vi(owner_id)),
                ("created_at", vi(project_created)),
                ("wip_limit", vi(0)),
                ("ai_merge_allowed", vi(1)),
                ("ai_direct_push_allowed", vi(1)),
            ],
        )?,
    };
    // Seed with the memberships already stored so incremental runs
    // only add what is new (a fresh project has none).
    let mut member_pairs: HashSet<(i64, i64)> = db
        .scan("project_members")
        .map_err(|e| format!("scan project_members: {e}"))?
        .iter()
        .filter(|r| cell_int(r, "project_members", "project_id") == Some(project_id))
        .filter_map(|r| {
            cell_int(r, "project_members", "user_id").map(|uid| (project_id, uid))
        })
        .collect();
    let mut member_count = 0;
    let mut add_member = |db: &mut (dyn Store + '_), _ctx: &mut Ctx, uid: i64, role: &str, count: &mut i64| -> Result<(), String> {
        if member_pairs.insert((project_id, uid)) {
            ins(
                db,
                "project_members",
                &[
                    ("project_id", vi(project_id)),
                    ("user_id", vi(uid)),
                    ("role", vt(role)),
                ],
            )?;
            *count += 1;
        }
        Ok(())
    };
    add_member(db, ctx, owner_id, "admin", &mut member_count)?;
    for m in &members {
        if let Some(uid) = ctx.users.ensure(db, m.get("user"), None) {
            let role = ctx.mapping.role(&m.str_or("role", ""));
            add_member(db, ctx, uid, &role, &mut member_count)?;
        }
    }

    // ---- repository ----------------------------------------------------
    let mut repo_id: Option<i64> = None;
    let mut repo_name: Option<String> = None;
    let mut repo_dir: Option<PathBuf> = None;
    // Incremental mode reuses the repository the project already has
    // (its mirror on disk is the one the first import registered).
    if existing.is_some() {
        if let Some(row) = db
            .scan("repositories")
            .map_err(|e| format!("scan repositories: {e}"))?
            .iter()
            .find(|r| cell_int(r, "repositories", "project_id") == Some(project_id))
        {
            let disk = cell_text(row, "repositories", "disk_path");
            let dir = ctx.data_dir.join("repos").join(&disk);
            if !dir.is_dir() {
                ctx.warnings.push(format!(
                    "project {key}: existing repository dir {} not found on disk; pull requests are checked against it as-is",
                    dir.display()
                ));
            }
            repo_id = Some(row.rowid as i64);
            repo_name = Some(cell_text(row, "repositories", "name"));
            repo_dir = Some(dir);
        }
    }
    if repo_id.is_none() {
    if let Some(repo_doc) = project_doc.get("repo") {
        if !repo_doc.is_null() {
            let name = repo_doc.str_or("name", key);
            let mirror_rel = repo_doc.str_or("mirror", "");
            let src = ctx.export_dir.join(&mirror_rel);
            let dst = ctx.data_dir.join("repos").join(key).join(format!("{name}.git"));
            if !mirror_rel.is_empty() && src.is_dir() {
                if !dst.exists() {
                    copy_dir_recursive(&src, &dst)?;
                } else {
                    ctx.warnings.push(format!(
                        "project {key}: repository dir {} already existed; registered as-is",
                        dst.display()
                    ));
                }
                let default_branch =
                    git_default_branch(&dst).unwrap_or_else(|| "main".to_string());
                let rid = ins(
                    db,
                    "repositories",
                    &[
                        ("project_id", vi(project_id)),
                        ("name", vt(&name)),
                        ("disk_path", vt(&format!("{key}/{name}.git"))),
                        ("default_branch", vt(&default_branch)),
                        ("created_at", vi(project_created)),
                    ],
                )?;
                repo_id = Some(rid);
                repo_name = Some(name);
                repo_dir = Some(dst);
            } else {
                ctx.warnings.push(format!(
                    "project {key}: mirror {mirror_rel} not found in export; no repository registered"
                ));
            }
        }
    }
    }

    // ---- issues ----------------------------------------------------------
    let issues_doc = load_json_opt(&pdir.join("issues.json")).unwrap_or(J::Arr(vec![]));
    let issues = issues_doc.as_arr().cloned().unwrap_or_default();
    let mut used_numbers: HashSet<i64> = db
        .scan("issues")
        .map_err(|e| format!("scan issues: {e}"))?
        .iter()
        .filter(|r| cell_int(r, "issues", "project_id") == Some(project_id))
        .filter_map(|r| cell_int(r, "issues", "number"))
        .collect();
    // Issues already stored for this project (incremental mode):
    // source number -> rowid. A fresh project has none, so this map
    // is empty and every issue takes the insert path below.
    let preexisting_issues: HashMap<i64, i64> = db
        .scan("issues")
        .map_err(|e| format!("scan issues: {e}"))?
        .iter()
        .filter(|r| cell_int(r, "issues", "project_id") == Some(project_id))
        .filter_map(|r| {
            cell_int(r, "issues", "number").map(|n| (n, r.rowid as i64))
        })
        .collect();
    // The same pre-existing issues with their full rows, for the
    // Sync content comparison (empty for a fresh project).
    let preexisting_issue_rows: HashMap<i64, Row> = db
        .scan("issues")
        .map_err(|e| format!("scan issues: {e}"))?
        .iter()
        .filter(|r| cell_int(r, "issues", "project_id") == Some(project_id))
        .filter_map(|r| cell_int(r, "issues", "number").map(|n| (n, r.clone())))
        .collect();
    // Issues this source already imported into the target on an
    // earlier merged run (mode IntoExisting only): source number ->
    // rowid, resolved through the per-source baseline entries, NOT
    // through the numbers stored in the target.  A baseline entry
    // whose row has since been removed from the target is ignored,
    // so the issue is imported again below.
    let baseline_issue_ids: HashMap<i64, i64> = if mode == ImportMode::IntoExisting {
        let valid_ids: HashSet<i64> = preexisting_issue_rows
            .values()
            .map(|r| r.rowid as i64)
            .collect();
        sync_state
            .entries
            .iter()
            .filter(|((kind, _), _)| kind == "issue")
            .filter_map(|((_, k), e)| {
                k.strip_prefix(&baseline_prefix)
                    .and_then(|rest| rest.parse::<i64>().ok())
                    .filter(|_| valid_ids.contains(&e.dest_id))
                    .map(|n| (n, e.dest_id))
            })
            .collect()
    } else {
        HashMap::new()
    };
    // For a merged-in project the pre-existing numbers of the
    // target must NOT seed the source-number map: they belong to
    // another source's issues.  The map is filled per issue below
    // (baseline-matched and newly inserted issues only), which is
    // also what parent links of new issues resolve against.
    let mut number_map: HashMap<i64, i64> = if mode == ImportMode::IntoExisting {
        HashMap::new()
    } else {
        preexisting_issues.clone()
    }; // source number -> rowid
    let mut renumbered_detail: Vec<J> = Vec::new();
    let mut pending_parents: Vec<(i64, i64)> = Vec::new(); // (rowid, source parent number)
    // Parent-link changes for pre-existing issues (sync):
    // (rowid, source parent number; 0 clears the link).
    let mut pending_parent_updates: Vec<(i64, i64)> = Vec::new();
    let (mut n_issues, mut n_journals, mut n_time, mut n_renumbered) = (0i64, 0i64, 0i64, 0i64);
    let (mut n_issues_existing, mut n_journals_appended, mut n_time_appended) = (0i64, 0i64, 0i64);
    // Sync counters (all zero unless the matching --sync-*
    // flag enabled propagation for this run).
    let (mut n_journals_updated, mut n_journals_deleted) = (0i64, 0i64);
    let (mut n_time_updated, mut n_time_deleted) = (0i64, 0i64);
    let (mut n_wiki_updated, mut n_wiki_deleted) = (0i64, 0i64);
    let (mut n_pulls_updated, mut n_pulls_deleted) = (0i64, 0i64);
    let mut n_issues_deleted = 0i64;
    let mut updated_issues: HashSet<i64> = HashSet::new();
    let mut sync_conflicts: Vec<J> = Vec::new();

    for issue in &issues {
        let source_number = issue.get("number").and_then(|v| v.as_i64()).unwrap_or(0);
        // Append-only path (incremental mode): the issue is already
        // imported, so only its journals and time entries are
        // considered, and only the ones not already stored. The
        // issue row itself is never updated.
        let existing_issue_id = if source_number > 0 {
            match mode {
                // A merged-in source recognises its own issues
                // only through its baseline; a stored issue that
                // merely shares the number is a different issue.
                ImportMode::IntoExisting => baseline_issue_ids.get(&source_number).copied(),
                _ => preexisting_issues.get(&source_number).copied(),
            }
        } else {
            None
        };
        if let Some(issue_id) = existing_issue_id {
            if source_number > 0 {
                number_map.insert(source_number, issue_id);
            }
            let issue_created = iso_or(jstr(issue, "created_at").as_deref(), project_created);
            let author_id = ctx
                .users
                .ensure(db, issue.get("author"), None)
                .unwrap_or(owner_id);

            // ---- propagate a source-side update of the
            // issue row itself (only with --sync-updates). The
            // three-hash rule from the sync baseline section decides:
            // target still equals the baseline -> apply; target has
            // diverged -> conflict, never overwrite.
            let mut issue_conflicted = false;
            if sync_on && source_number > 0 {
                let src_fields = resolve_issue_fields(ctx, db, issue, owner_id)?;
                let src_hash = src_fields.hash();
                if let Some(dst_row) = preexisting_issue_rows.get(&source_number) {
                    let dst_hash = IssueFields::from_row(dst_row).hash();
                    let key_s = issue_bkey(source_number);
                    match sync_state.get("issue", &key_s).map(|b| b.hash.clone()) {
                        Some(base) if base == dst_hash => {
                            if src_hash != base && ctx.sync_updates {
                                let src_updated = iso_or(
                                    jstr(issue, "updated_at").as_deref(),
                                    issue_created,
                                );
                                db.update_partial(
                                    "issues",
                                    issue_id as u64,
                                    &Patch::new()
                                        .set("tracker_id", vi(src_fields.tracker_id))
                                        .set("status_id", vi(src_fields.status_id))
                                        .set("subject", vt(&src_fields.subject))
                                        .set("description", vt(&src_fields.description))
                                        .set("author_id", vi(src_fields.author_id))
                                        .set("assignee_id", voi(src_fields.assignee_id))
                                        .set("priority", vi(src_fields.priority))
                                        .set("start_date", vot(src_fields.start_date.as_deref()))
                                        .set("due_date", vot(src_fields.due_date.as_deref()))
                                        .set("estimated_hours", vof(src_fields.estimated_hours))
                                        .set("done_ratio", voi(src_fields.done_ratio))
                                        .set("updated_at", vi(src_updated)),
                                )
                                .map_err(|e| format!("sync issue #{source_number}: {e}"))?;
                                update_search_doc(
                                    db,
                                    "issue",
                                    issue_id,
                                    &src_fields.subject,
                                    &src_fields.description,
                                )?;
                                sync_state.set("issue", &key_s, issue_id, src_hash.clone());
                                updated_issues.insert(issue_id);
                            }
                        }
                        Some(_) => {
                            if src_hash == dst_hash {
                                // Both sides moved to the same
                                // content: adopt as the new baseline.
                                sync_state.set("issue", &key_s, issue_id, src_hash.clone());
                            } else if ctx.sync_updates {
                                sync_conflicts.push(conflict_obj(
                                    "issue",
                                    &key_s,
                                    CONFLICT_LOCAL_EDIT,
                                ));
                                issue_conflicted = true;
                            }
                        }
                        None => {
                            if src_hash == dst_hash {
                                sync_state.set("issue", &key_s, issue_id, src_hash.clone());
                            } else if ctx.sync_updates {
                                sync_conflicts.push(conflict_obj(
                                    "issue",
                                    &key_s,
                                    CONFLICT_NO_BASELINE,
                                ));
                                issue_conflicted = true;
                            }
                        }
                    }
                    // A parent-link move is part of the update
                    // propagation; it is applied in the second pass
                    // (the parent may be imported later in this run).
                    if ctx.sync_updates && !issue_conflicted {
                        let parent = issue
                            .get("parent_number")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        pending_parent_updates.push((issue_id, parent));
                    }
                }
            }

            // The issue's stored journals, indexed three ways: the
            // full fingerprint set (the dedupe identity),
            // (user, created_at) -> rowids (the sync identity), and
            // rowid -> content hash (the sync comparison).
            let dest_journal_rows: Vec<Row> = db
                .scan("journals")
                .map_err(|e| format!("scan journals: {e}"))?
                .iter()
                .filter(|r| cell_int(r, "journals", "issue_id") == Some(issue_id))
                .cloned()
                .collect();
            let mut seen_journals: HashSet<(i64, i64, String, String)> = dest_journal_rows
                .iter()
                .map(|r| {
                    (
                        cell_int(r, "journals", "user_id").unwrap_or(0),
                        cell_int(r, "journals", "created_at").unwrap_or(0),
                        cell_text(r, "journals", "comment"),
                        cell_text(r, "journals", "details"),
                    )
                })
                .collect();
            let mut journal_by_identity: HashMap<(i64, i64), Vec<i64>> = HashMap::new();
            let mut journal_hash_by_id: HashMap<i64, String> = HashMap::new();
            for r in &dest_journal_rows {
                let uid = cell_int(r, "journals", "user_id").unwrap_or(0);
                let created = cell_int(r, "journals", "created_at").unwrap_or(0);
                journal_by_identity
                    .entry((uid, created))
                    .or_default()
                    .push(r.rowid as i64);
                journal_hash_by_id.insert(
                    r.rowid as i64,
                    journal_hash(
                        &cell_text(r, "journals", "comment"),
                        &cell_text(r, "journals", "details"),
                    ),
                );
            }
            let mut src_journal_keys: HashSet<String> = HashSet::new();
            if let Some(journals) = issue.get("journals").and_then(|v| v.as_arr()) {
                for journal in journals {
                    let juid = ctx
                        .users
                        .ensure(db, journal.get("user"), None)
                        .unwrap_or(author_id);
                    let comment = if journal.str_or("kind", "comment") == "detail" {
                        None
                    } else {
                        journal.get("comment").and_then(|v| v.as_str())
                    };
                    let j_created = iso_or(jstr(journal, "created_at").as_deref(), issue_created);
                    let details = journal.str_or("details", "");
                    let fingerprint = (
                        juid,
                        j_created,
                        comment.unwrap_or("").to_string(),
                        details.clone(),
                    );
                    let jkey = format!("{baseline_prefix}{source_number}|{juid}|{j_created}");
                    src_journal_keys.insert(jkey.clone());
                    if seen_journals.contains(&fingerprint) {
                        // Already stored with this exact content:
                        // adopt the baseline if it is missing (rows
                        // imported before sync baselines).
                        if sync_state.get("journal", &jkey).is_none() {
                            if let Some(rid) = dest_journal_rows
                                .iter()
                                .find(|r| {
                                    cell_int(r, "journals", "user_id").unwrap_or(0) == juid
                                        && cell_int(r, "journals", "created_at").unwrap_or(0)
                                            == j_created
                                        && cell_text(r, "journals", "comment")
                                            == comment.unwrap_or("")
                                        && cell_text(r, "journals", "details") == details
                                })
                                .map(|r| r.rowid as i64)
                            {
                                sync_state.set(
                                    "journal",
                                    &jkey,
                                    rid,
                                    journal_hash(comment.unwrap_or(""), &details),
                                );
                            }
                        }
                        continue;
                    }
                    // Same identity (user, created_at) but different
                    // content: the source edited this note. With
                    // --sync-updates, rewrite it in place when the
                    // stored row still matches the baseline; without
                    // the flag, the append-only behaviour applies (the
                    // edited note is appended as a new one).
                    let identity_match = journal_by_identity
                        .get(&(juid, j_created))
                        .and_then(|ids| ids.first().copied());
                    if let Some(rid) = identity_match {
                        if sync_on && ctx.sync_updates {
                            let src_hash = journal_hash(comment.unwrap_or(""), &details);
                            let dst_hash = journal_hash_by_id
                                .get(&rid)
                                .cloned()
                                .unwrap_or_default();
                            match sync_state.get("journal", &jkey).map(|b| b.hash.clone()) {
                                Some(base) if base == dst_hash => {
                                    db.update_partial(
                                        "journals",
                                        rid as u64,
                                        &Patch::new()
                                            .set("comment", vot(comment))
                                            .set("details", vt(&details)),
                                    )
                                    .map_err(|e| format!("sync journal {jkey}: {e}"))?;
                                    sync_state.set("journal", &jkey, rid, src_hash.clone());
                                    journal_hash_by_id.insert(rid, src_hash);
                                    seen_journals.insert(fingerprint);
                                    n_journals_updated += 1;
                                }
                                Some(_) => {
                                    sync_conflicts.push(conflict_obj(
                                        "journal",
                                        &jkey,
                                        CONFLICT_LOCAL_EDIT,
                                    ));
                                }
                                None => {
                                    sync_conflicts.push(conflict_obj(
                                        "journal",
                                        &jkey,
                                        CONFLICT_NO_BASELINE,
                                    ));
                                }
                            }
                            continue;
                        }
                    }
                    let jid = ins(
                        db,
                        "journals",
                        &[
                            ("issue_id", vi(issue_id)),
                            ("user_id", vi(juid)),
                            ("comment", vot(comment)),
                            ("details", vt(&details)),
                            ("created_at", vi(j_created)),
                        ],
                    )?;
                    seen_journals.insert(fingerprint);
                    sync_state.set(
                        "journal",
                        &jkey,
                        jid,
                        journal_hash(comment.unwrap_or(""), &details),
                    );
                    n_journals_appended += 1;
                }
            }
            // ---- propagate source-side journal deletions
            // (only with --sync-deletes). Baseline entries for this
            // issue whose identity the export no longer carries are
            // deletion candidates; the stored row must still match
            // its baseline exactly, otherwise it is a conflict.
            if sync_on && ctx.sync_deletes && source_number > 0 {
                let prefix = format!("{baseline_prefix}{source_number}|");
                for jk in sync_state.keys_of("journal") {
                    if !jk.starts_with(&prefix) || src_journal_keys.contains(&jk) {
                        continue;
                    }
                    let entry = sync_state.get("journal", &jk).unwrap().clone();
                    match journal_hash_by_id.get(&entry.dest_id) {
                        None => {
                            // Already gone on the target side.
                            sync_state.remove("journal", &jk);
                        }
                        Some(h) if *h == entry.hash => {
                            del(db, "journals", entry.dest_id)?;
                            sync_state.remove("journal", &jk);
                            n_journals_deleted += 1;
                        }
                        Some(_) => {
                            sync_conflicts.push(conflict_obj(
                                "journal",
                                &jk,
                                CONFLICT_LOCAL_EDIT_DELETE,
                            ));
                        }
                    }
                }
            }
            // Same treatment for time entries. The dedupe
            // fingerprint is the full content tuple; the sync
            // identity is (user, spent_on, created_at), with
            // (hours, activity, comment) as the compared content.
            let dest_time_rows: Vec<Row> = db
                .scan("time_entries")
                .map_err(|e| format!("scan time_entries: {e}"))?
                .iter()
                .filter(|r| cell_int(r, "time_entries", "issue_id") == Some(issue_id))
                .cloned()
                .collect();
            let time_hours_of = |r: &Row| -> f64 {
                match cell(r, "time_entries", "hours") {
                    Value::Float(f) => f,
                    Value::Int(i) => i as f64,
                    _ => 0.0,
                }
            };
            let mut seen_time: HashSet<(i64, String, u64, String, String, i64)> =
                dest_time_rows
                    .iter()
                    .map(|r| {
                        (
                            cell_int(r, "time_entries", "user_id").unwrap_or(0),
                            cell_text(r, "time_entries", "spent_on"),
                            time_hours_of(r).to_bits(),
                            cell_text(r, "time_entries", "activity"),
                            cell_text(r, "time_entries", "comment"),
                            cell_int(r, "time_entries", "created_at").unwrap_or(0),
                        )
                    })
                    .collect();
            let mut time_by_identity: HashMap<(i64, String, i64), Vec<i64>> = HashMap::new();
            let mut time_hash_by_id: HashMap<i64, String> = HashMap::new();
            for r in &dest_time_rows {
                let uid = cell_int(r, "time_entries", "user_id").unwrap_or(0);
                let spent_on = cell_text(r, "time_entries", "spent_on");
                let created = cell_int(r, "time_entries", "created_at").unwrap_or(0);
                time_by_identity
                    .entry((uid, spent_on, created))
                    .or_default()
                    .push(r.rowid as i64);
                time_hash_by_id.insert(
                    r.rowid as i64,
                    time_hash(
                        time_hours_of(r),
                        &cell_text(r, "time_entries", "activity"),
                        &cell_text(r, "time_entries", "comment"),
                    ),
                );
            }
            let mut src_time_keys: HashSet<String> = HashSet::new();
            if let Some(entries) = issue.get("time_entries").and_then(|v| v.as_arr()) {
                for entry in entries {
                    let Some(spent_on) = jdate(entry, "spent_on") else {
                        ctx.warnings.push(format!(
                            "project {key} issue #{source_number}: time entry without a valid spent_on skipped"
                        ));
                        continue;
                    };
                    let Some(hours) = entry.get("hours").and_then(|v| v.as_f64()) else {
                        continue;
                    };
                    if hours <= 0.0 {
                        continue;
                    }
                    let Some(tuid) = ctx.users.ensure(db, entry.get("user"), None) else {
                        continue;
                    };
                    let activity =
                        ctx.mapping.activity(entry.get("activity").and_then(|v| v.as_str()));
                    let t_created = iso_or(jstr(entry, "created_at").as_deref(), issue_created);
                    let t_comment = entry.str_or("comment", "");
                    let fingerprint = (
                        tuid,
                        spent_on.clone(),
                        hours.to_bits(),
                        activity.clone(),
                        t_comment.clone(),
                        t_created,
                    );
                    let tkey = format!("{baseline_prefix}{source_number}|{tuid}|{spent_on}|{t_created}");
                    src_time_keys.insert(tkey.clone());
                    if seen_time.contains(&fingerprint) {
                        // Already stored with this exact content:
                        // adopt the baseline if it is missing.
                        if sync_state.get("time_entry", &tkey).is_none() {
                            if let Some(rid) = dest_time_rows
                                .iter()
                                .find(|r| {
                                    cell_int(r, "time_entries", "user_id").unwrap_or(0) == tuid
                                        && cell_text(r, "time_entries", "spent_on") == spent_on
                                        && time_hours_of(r).to_bits() == hours.to_bits()
                                        && cell_text(r, "time_entries", "activity") == activity
                                        && cell_text(r, "time_entries", "comment") == t_comment
                                        && cell_int(r, "time_entries", "created_at").unwrap_or(0)
                                            == t_created
                                })
                                .map(|r| r.rowid as i64)
                            {
                                sync_state.set(
                                    "time_entry",
                                    &tkey,
                                    rid,
                                    time_hash(hours, &activity, &t_comment),
                                );
                            }
                        }
                        continue;
                    }
                    // Same identity, different content: a source-side
                    // edit. In-place rewrite under --sync-updates
                    // when the stored row matches its baseline;
                    // otherwise append-as-new.
                    let identity_match = time_by_identity
                        .get(&(tuid, spent_on.clone(), t_created))
                        .and_then(|ids| ids.first().copied());
                    if let Some(rid) = identity_match {
                        if sync_on && ctx.sync_updates {
                            let src_hash = time_hash(hours, &activity, &t_comment);
                            let dst_hash =
                                time_hash_by_id.get(&rid).cloned().unwrap_or_default();
                            match sync_state.get("time_entry", &tkey).map(|b| b.hash.clone()) {
                                Some(base) if base == dst_hash => {
                                    db.update_partial(
                                        "time_entries",
                                        rid as u64,
                                        &Patch::new()
                                            .set("hours", vf(hours))
                                            .set("activity", vt(&activity))
                                            .set("comment", vt(&t_comment)),
                                    )
                                    .map_err(|e| format!("sync time entry {tkey}: {e}"))?;
                                    sync_state.set("time_entry", &tkey, rid, src_hash.clone());
                                    time_hash_by_id.insert(rid, src_hash);
                                    seen_time.insert(fingerprint);
                                    n_time_updated += 1;
                                }
                                Some(_) => {
                                    sync_conflicts.push(conflict_obj(
                                        "time_entry",
                                        &tkey,
                                        CONFLICT_LOCAL_EDIT,
                                    ));
                                }
                                None => {
                                    sync_conflicts.push(conflict_obj(
                                        "time_entry",
                                        &tkey,
                                        CONFLICT_NO_BASELINE,
                                    ));
                                }
                            }
                            continue;
                        }
                    }
                    let tid = ins(
                        db,
                        "time_entries",
                        &[
                            ("issue_id", vi(issue_id)),
                            ("user_id", vi(tuid)),
                            ("spent_on", vt(&spent_on)),
                            ("hours", vf(hours)),
                            ("activity", vt(&activity)),
                            ("comment", vt(&t_comment)),
                            ("created_at", vi(t_created)),
                        ],
                    )?;
                    seen_time.insert(fingerprint);
                    sync_state.set(
                        "time_entry",
                        &tkey,
                        tid,
                        time_hash(hours, &activity, &t_comment),
                    );
                    n_time_appended += 1;
                }
            }
            // ---- propagate source-side time-entry
            // deletions (only with --sync-deletes), same rule as
            // journals above.
            if sync_on && ctx.sync_deletes && source_number > 0 {
                let prefix = format!("{baseline_prefix}{source_number}|");
                for tk in sync_state.keys_of("time_entry") {
                    if !tk.starts_with(&prefix) || src_time_keys.contains(&tk) {
                        continue;
                    }
                    let entry = sync_state.get("time_entry", &tk).unwrap().clone();
                    match time_hash_by_id.get(&entry.dest_id) {
                        None => {
                            sync_state.remove("time_entry", &tk);
                        }
                        Some(h) if *h == entry.hash => {
                            del(db, "time_entries", entry.dest_id)?;
                            sync_state.remove("time_entry", &tk);
                            n_time_deleted += 1;
                        }
                        Some(_) => {
                            sync_conflicts.push(conflict_obj(
                                "time_entry",
                                &tk,
                                CONFLICT_LOCAL_EDIT_DELETE,
                            ));
                        }
                    }
                }
            }
            n_issues_existing += 1;
            continue;
        }
        // Field resolution is shared with the sync comparison
        // (resolve_issue_fields), so the baseline recorded below is
        // exactly what a later sync run recomputes for this issue.
        let fields = resolve_issue_fields(ctx, db, issue, owner_id)?;
        let tracker_id = fields.tracker_id;
        let status_id = fields.status_id;
        let priority = fields.priority;
        let author_id = fields.author_id;
        let assignee_id = fields.assignee_id;
        // source_number was computed at the top of the loop.
        let number = if source_number > 0 && !used_numbers.contains(&source_number) {
            source_number
        } else {
            let next = used_numbers.iter().max().copied().unwrap_or(0) + 1;
            if source_number > 0 {
                n_renumbered += 1;
                // Never renumber silently: the report lists every
                // old -> new assignment, so references the operator
                // has to update stay discoverable.
                renumbered_detail.push(report_obj(vec![
                    ("source_number", jnum(source_number)),
                    ("assigned_number", jnum(next)),
                    ("subject", J::Str(issue.str_or("subject", ""))),
                ]));
            }
            next
        };
        used_numbers.insert(number);
        let created = iso_or(jstr(issue, "created_at").as_deref(), project_created);
        let updated = iso_or(jstr(issue, "updated_at").as_deref(), created);
        let issue_id = ins(
            db,
            "issues",
            &[
                ("project_id", vi(project_id)),
                ("number", vi(number)),
                ("tracker_id", vi(tracker_id)),
                ("status_id", vi(status_id)),
                ("subject", vt(&fields.subject)),
                ("description", vt(&fields.description)),
                ("author_id", vi(author_id)),
                ("assignee_id", voi(assignee_id)),
                ("priority", vi(priority)),
                ("start_date", vot(fields.start_date.as_deref())),
                ("due_date", vot(fields.due_date.as_deref())),
                ("estimated_hours", vof(fields.estimated_hours)),
                ("done_ratio", voi(fields.done_ratio)),
                ("parent_issue_id", Value::Null),
                ("created_at", vi(created)),
                ("updated_at", vi(updated)),
            ],
        )?;
        if source_number > 0 {
            number_map.insert(source_number, issue_id);
            // Record the sync baseline for the row just imported.
            sync_state.set(
                "issue",
                &issue_bkey(source_number),
                issue_id,
                fields.hash(),
            );
        }
        if let Some(parent) = issue.get("parent_number").and_then(|v| v.as_i64()) {
            pending_parents.push((issue_id, parent));
        }
        n_issues += 1;
        ins(
            db,
            "search_docs",
            &[
                ("kind", vt("issue")),
                ("title", vt(&issue.str_or("subject", ""))),
                ("body", vt(&issue.str_or("description", ""))),
                ("ref_id", vi(issue_id)),
                ("project_id", vi(project_id)),
            ],
        )?;

        // journals
        if let Some(journals) = issue.get("journals").and_then(|v| v.as_arr()) {
            for journal in journals {
                let juid = ctx
                    .users
                    .ensure(db, journal.get("user"), None)
                    .unwrap_or(author_id);
                let comment = if journal.str_or("kind", "comment") == "detail" {
                    None
                } else {
                    journal.get("comment").and_then(|v| v.as_str())
                };
                let j_created = iso_or(jstr(journal, "created_at").as_deref(), created);
                let jid = ins(
                    db,
                    "journals",
                    &[
                        ("issue_id", vi(issue_id)),
                        ("user_id", vi(juid)),
                        ("comment", vot(comment)),
                        ("details", vt(&journal.str_or("details", ""))),
                        ("created_at", vi(j_created)),
                    ],
                )?;
                if source_number > 0 {
                    sync_state.set(
                        "journal",
                        &format!("{baseline_prefix}{source_number}|{juid}|{j_created}"),
                        jid,
                        journal_hash(
                            comment.unwrap_or(""),
                            &journal.str_or("details", ""),
                        ),
                    );
                }
                n_journals += 1;
            }
        }
        // time entries
        if let Some(entries) = issue.get("time_entries").and_then(|v| v.as_arr()) {
            for entry in entries {
                let Some(spent_on) = jdate(entry, "spent_on") else {
                    ctx.warnings.push(format!(
                        "project {key} issue #{source_number}: time entry without a valid spent_on skipped"
                    ));
                    continue;
                };
                let Some(hours) = entry.get("hours").and_then(|v| v.as_f64()) else {
                    continue;
                };
                if hours <= 0.0 {
                    continue;
                }
                let Some(tuid) = ctx.users.ensure(db, entry.get("user"), None) else {
                    continue;
                };
                let activity =
                    ctx.mapping.activity(entry.get("activity").and_then(|v| v.as_str()));
                let t_created = iso_or(jstr(entry, "created_at").as_deref(), created);
                let tid = ins(
                    db,
                    "time_entries",
                    &[
                        ("issue_id", vi(issue_id)),
                        ("user_id", vi(tuid)),
                        ("spent_on", vt(&spent_on)),
                        ("hours", vf(hours)),
                        ("activity", vt(&activity)),
                        ("comment", vt(&entry.str_or("comment", ""))),
                        ("created_at", vi(t_created)),
                    ],
                )?;
                if source_number > 0 {
                    sync_state.set(
                        "time_entry",
                        &format!("{baseline_prefix}{source_number}|{tuid}|{spent_on}|{t_created}"),
                        tid,
                        time_hash(hours, &activity, &entry.str_or("comment", "")),
                    );
                }
                n_time += 1;
            }
        }
    }
    for (rowid, parent_number) in pending_parents {
        if let Some(parent_id) = number_map.get(&parent_number) {
            if *parent_id != rowid {
                db.update_partial(
                    "issues",
                    rowid as u64,
                    &Patch::new().set("parent_issue_id", vi(*parent_id)),
                )
                .map_err(|e| format!("patch parent of issue {rowid}: {e}"))?;
            }
        } else {
            ctx.warnings.push(format!(
                "project {key}: parent issue #{parent_number} not found; parent link dropped"
            ));
        }
    }

    // ---- parent-link updates for pre-existing issues ----
    // Applied only for issues the content pass did not flag as
    // conflicted (they were never queued otherwise). A parent move
    // counts as an update of the issue.
    if sync_on && ctx.sync_updates && !pending_parent_updates.is_empty() {
        let current_parents: HashMap<i64, Option<i64>> = db
            .scan("issues")
            .map_err(|e| format!("scan issues: {e}"))?
            .iter()
            .filter(|r| cell_int(r, "issues", "project_id") == Some(project_id))
            .map(|r| (r.rowid as i64, cell_int(r, "issues", "parent_issue_id")))
            .collect();
        for (rowid, parent_number) in pending_parent_updates {
            let target = if parent_number == 0 {
                None
            } else {
                match number_map.get(&parent_number) {
                    Some(pid) if *pid != rowid => Some(*pid),
                    _ => continue,
                }
            };
            if current_parents.get(&rowid).copied().flatten() != target {
                db.update_partial(
                    "issues",
                    rowid as u64,
                    &Patch::new().set("parent_issue_id", voi(target)),
                )
                .map_err(|e| format!("patch parent of issue {rowid}: {e}"))?;
                updated_issues.insert(rowid);
            }
        }
    }

    // ---- propagate source-side issue deletions ---------
    // Only with --sync-deletes. A baseline issue whose number the
    // export no longer carries is deleted — with its journals,
    // time entries, commit links and search document — but ONLY
    // when the issue and every imported child row still match
    // their baselines exactly. Any local divergence makes the
    // whole issue a conflict and nothing under it is touched.
    // Rows created locally (no baseline) are never candidates.
    if sync_on && ctx.sync_deletes {
        let src_numbers: HashSet<i64> = issues
            .iter()
            .filter_map(|i| i.get("number").and_then(|v| v.as_i64()))
            .collect();
        for key_s in sync_state.keys_of("issue") {
            let num: i64 = key_s.parse().unwrap_or(0);
            if num <= 0 || src_numbers.contains(&num) {
                continue;
            }
            let entry = sync_state.get("issue", &key_s).unwrap().clone();
            let prefix = format!("{num}|");
            let child_keys: Vec<(String, String)> = ["journal", "time_entry"]
                .iter()
                .flat_map(|kind| {
                    sync_state
                        .keys_of(kind)
                        .into_iter()
                        .filter(|k| k.starts_with(&prefix))
                        .map(move |k| (kind.to_string(), k))
                })
                .collect();
            let dest_row = db
                .scan("issues")
                .map_err(|e| format!("scan issues: {e}"))?
                .iter()
                .find(|r| {
                    r.rowid as i64 == entry.dest_id
                        && cell_int(r, "issues", "project_id") == Some(project_id)
                })
                .cloned();
            let Some(dest_row) = dest_row else {
                // Already gone on the target side: just drop the
                // baseline entries.
                for (kind, ck) in &child_keys {
                    sync_state.remove(kind, ck);
                }
                sync_state.remove("issue", &key_s);
                continue;
            };
            let mut clean = IssueFields::from_row(&dest_row).hash() == entry.hash;
            if clean {
                // Every imported child must also be untouched.
                for (kind, ck) in &child_keys {
                    let centry = sync_state.get(kind, ck).unwrap().clone();
                    let table = if kind == "journal" { "journals" } else { "time_entries" };
                    let row = db
                        .scan(table)
                        .map_err(|e| format!("scan {table}: {e}"))?
                        .iter()
                        .find(|r| r.rowid as i64 == centry.dest_id)
                        .cloned();
                    let ok = match (kind.as_str(), row) {
                        (.., Some(r)) if kind == "journal" => {
                            journal_hash(
                                &cell_text(&r, "journals", "comment"),
                                &cell_text(&r, "journals", "details"),
                            ) == centry.hash
                        }
                        (.., Some(r)) => {
                            let hours = match cell(&r, "time_entries", "hours") {
                                Value::Float(f) => f,
                                Value::Int(i) => i as f64,
                                _ => 0.0,
                            };
                            time_hash(
                                hours,
                                &cell_text(&r, "time_entries", "activity"),
                                &cell_text(&r, "time_entries", "comment"),
                            ) == centry.hash
                        }
                        _ => false,
                    };
                    if !ok {
                        clean = false;
                        break;
                    }
                }
            }
            if !clean {
                sync_conflicts.push(conflict_obj(
                    "issue",
                    &key_s,
                    CONFLICT_LOCAL_EDIT_DELETE,
                ));
                continue;
            }
            let issue_id = entry.dest_id;
            for table in ["journals", "time_entries", "issue_commits"] {
                let key_col = "issue_id";
                for r in db.scan(table).map_err(|e| format!("scan {table}: {e}"))? {
                    if cell_int(&r, table, key_col) == Some(issue_id) {
                        del(db, table, r.rowid as i64)?;
                    }
                }
            }
            for r in db
                .scan("pr_issue_links")
                .map_err(|e| format!("scan pr_issue_links: {e}"))?
            {
                if cell_int(&r, "pr_issue_links", "issue_id") == Some(issue_id) {
                    del(db, "pr_issue_links", r.rowid as i64)?;
                }
            }
            // Children of the deleted issue lose their parent link
            // rather than pointing at a row that no longer exists.
            for r in db.scan("issues").map_err(|e| format!("scan issues: {e}"))? {
                if cell_int(&r, "issues", "parent_issue_id") == Some(issue_id) {
                    db.update_partial(
                        "issues",
                        r.rowid,
                        &Patch::new().set("parent_issue_id", Value::Null),
                    )
                    .map_err(|e| format!("unlink child issue: {e}"))?;
                }
            }
            delete_search_doc(db, "issue", issue_id)?;
            del(db, "issues", issue_id)?;
            for (kind, ck) in &child_keys {
                sync_state.remove(kind, ck);
            }
            sync_state.remove("issue", &key_s);
            n_issues_deleted += 1;
        }
    }

    // ---- wiki --------------------------------------------------------------
    let wiki_doc = load_json_opt(&pdir.join("wiki.json")).unwrap_or(J::Arr(vec![]));
    let wiki_pages = wiki_doc.as_arr().cloned().unwrap_or_default();
    let mut title_map: HashMap<String, i64> = db
        .scan("wiki_pages")
        .map_err(|e| format!("scan wiki_pages: {e}"))?
        .iter()
        .filter(|r| cell_int(r, "wiki_pages", "project_id") == Some(project_id))
        .map(|r| (cell_text(r, "wiki_pages", "title"), r.rowid as i64))
        .collect();
    let mut pending_wiki_parents: Vec<(i64, String)> = Vec::new();
    let mut n_wiki = 0i64;
    for page in &wiki_pages {
        let title = page.str_or("title", "");
        if title.is_empty() {
            continue;
        }
        if let Some(&page_id) = title_map.get(&title) {
            // With --sync-updates, a source-side change to
            // an existing page is propagated version by version when
            // the stored page still matches its baseline; without
            // the flag the append-only behaviour stands (page skipped).
            if sync_on && ctx.sync_updates {
                let mut versions: Vec<J> = page
                    .get("versions")
                    .and_then(|v| v.as_arr())
                    .cloned()
                    .unwrap_or_default();
                versions.sort_by_key(|v| v.get("version").and_then(|n| n.as_i64()).unwrap_or(0));
                if !versions.is_empty() {
                    let mut dest_versions: Vec<Row> = db
                        .scan("wiki_versions")
                        .map_err(|e| format!("scan wiki_versions: {e}"))?
                        .iter()
                        .filter(|r| cell_int(r, "wiki_versions", "page_id") == Some(page_id))
                        .cloned()
                        .collect();
                    dest_versions
                        .sort_by_key(|r| cell_int(r, "wiki_versions", "version").unwrap_or(0));
                    let dest_parts: Vec<(String, i64, String, i64)> = dest_versions
                        .iter()
                        .map(|r| {
                            (
                                cell_text(r, "wiki_versions", "body"),
                                cell_int(r, "wiki_versions", "author_id").unwrap_or(0),
                                cell_text(r, "wiki_versions", "comment"),
                                cell_int(r, "wiki_versions", "created_at").unwrap_or(0),
                            )
                        })
                        .collect();
                    let dest_hash = wiki_hash(&dest_parts);
                    let first_created = iso_or(
                        jstr(&versions[0], "created_at").as_deref(),
                        project_created,
                    );
                    let created_by = ctx
                        .users
                        .ensure(db, versions[0].get("author"), None)
                        .unwrap_or(owner_id);
                    let mut src_parts: Vec<(String, i64, String, i64)> = Vec::new();
                    let mut last_created = first_created;
                    for v in &versions {
                        let v_created =
                            iso_or(jstr(v, "created_at").as_deref(), last_created);
                        last_created = v_created;
                        let v_author = ctx
                            .users
                            .ensure(db, v.get("author"), None)
                            .unwrap_or(created_by);
                        src_parts.push((
                            v.str_or("body", ""),
                            v_author,
                            v.str_or("comment", ""),
                            v_created,
                        ));
                    }
                    let src_hash = wiki_hash(&src_parts);
                    match sync_state.get("wiki", &title).map(|b| b.hash.clone()) {
                        Some(base) if base == dest_hash => {
                            if src_hash != base {
                                if src_parts.len() < dest_parts.len() && !ctx.sync_deletes {
                                    sync_conflicts.push(conflict_obj(
                                        "wiki",
                                        &title,
                                        "source removed wiki versions; not applied without --sync-deletes",
                                    ));
                                } else {
                                    for (idx, part) in src_parts.iter().enumerate() {
                                        if let Some(drow) = dest_versions.get(idx) {
                                            if dest_parts[idx] != *part {
                                                db.update_partial(
                                                    "wiki_versions",
                                                    drow.rowid,
                                                    &Patch::new()
                                                        .set("body", vt(&part.0))
                                                        .set("author_id", vi(part.1))
                                                        .set("comment", vt(&part.2))
                                                        .set("created_at", vi(part.3)),
                                                )
                                                .map_err(|e| {
                                                    format!("sync wiki '{title}': {e}")
                                                })?;
                                            }
                                        } else {
                                            ins(
                                                db,
                                                "wiki_versions",
                                                &[
                                                    ("page_id", vi(page_id)),
                                                    ("version", vi(idx as i64 + 1)),
                                                    ("body", vt(&part.0)),
                                                    ("author_id", vi(part.1)),
                                                    ("comment", vt(&part.2)),
                                                    ("created_at", vi(part.3)),
                                                ],
                                            )?;
                                        }
                                    }
                                    if src_parts.len() < dest_parts.len() {
                                        for drow in &dest_versions[src_parts.len()..] {
                                            del(db, "wiki_versions", drow.rowid as i64)?;
                                        }
                                    }
                                    let last = src_parts.last().cloned();
                                    db.update_partial(
                                        "wiki_pages",
                                        page_id as u64,
                                        &Patch::new()
                                            .set("current_version", vi(src_parts.len() as i64))
                                            .set(
                                                "updated_at",
                                                vi(last.as_ref().map(|p| p.3).unwrap_or(first_created)),
                                            ),
                                    )
                                    .map_err(|e| format!("sync wiki page '{title}': {e}"))?;
                                    update_search_doc(
                                        db,
                                        "wiki",
                                        page_id,
                                        &title,
                                        last.as_ref().map(|p| p.0.as_str()).unwrap_or(""),
                                    )?;
                                    sync_state.set("wiki", &title, page_id, src_hash);
                                    n_wiki_updated += 1;
                                }
                            }
                        }
                        Some(_) => {
                            if src_hash == dest_hash {
                                sync_state.set("wiki", &title, page_id, src_hash);
                            } else {
                                sync_conflicts.push(conflict_obj(
                                    "wiki",
                                    &title,
                                    CONFLICT_LOCAL_EDIT,
                                ));
                            }
                        }
                        None => {
                            if src_hash == dest_hash {
                                sync_state.set("wiki", &title, page_id, src_hash);
                            } else {
                                sync_conflicts.push(conflict_obj(
                                    "wiki",
                                    &title,
                                    CONFLICT_NO_BASELINE,
                                ));
                            }
                        }
                    }
                }
            } else {
                ctx.warnings.push(format!(
                    "project {key}: wiki page '{title}' already exists; skipped"
                ));
            }
            continue;
        }
        let mut versions: Vec<J> = page
            .get("versions")
            .and_then(|v| v.as_arr())
            .cloned()
            .unwrap_or_default();
        if versions.is_empty() {
            continue;
        }
        versions.sort_by_key(|v| v.get("version").and_then(|n| n.as_i64()).unwrap_or(0));
        let first_created = iso_or(
            jstr(&versions[0], "created_at").as_deref(),
            project_created,
        );
        let created_by = ctx
            .users
            .ensure(db, versions[0].get("author"), None)
            .unwrap_or(owner_id);
        let page_id = ins(
            db,
            "wiki_pages",
            &[
                ("project_id", vi(project_id)),
                ("title", vt(&title)),
                ("parent_id", Value::Null),
                ("current_version", vi(versions.len() as i64)),
                ("created_by", vi(created_by)),
                ("created_at", vi(first_created)),
                ("updated_at", vi(first_created)),
            ],
        )?;
        let mut last_created = first_created;
        let mut last_body = String::new();
        let mut sync_parts: Vec<(String, i64, String, i64)> = Vec::new();
        for (idx, version) in versions.iter().enumerate() {
            let v_created = iso_or(jstr(version, "created_at").as_deref(), last_created);
            last_created = v_created;
            last_body = version.str_or("body", "");
            let v_author = ctx
                .users
                .ensure(db, version.get("author"), None)
                .unwrap_or(created_by);
            ins(
                db,
                "wiki_versions",
                &[
                    ("page_id", vi(page_id)),
                    ("version", vi(idx as i64 + 1)),
                    ("body", vt(&last_body)),
                    ("author_id", vi(v_author)),
                    ("comment", vt(&version.str_or("comment", ""))),
                    ("created_at", vi(v_created)),
                ],
            )?;
            sync_parts.push((
                last_body.clone(),
                v_author,
                version.str_or("comment", ""),
                v_created,
            ));
        }
        db.update_partial(
            "wiki_pages",
            page_id as u64,
            &Patch::new().set("updated_at", vi(last_created)),
        )
        .map_err(|e| format!("patch wiki page {page_id}: {e}"))?;
        sync_state.set("wiki", &title, page_id, wiki_hash(&sync_parts));
        ins(
            db,
            "search_docs",
            &[
                ("kind", vt("wiki")),
                ("title", vt(&title)),
                ("body", vt(&last_body)),
                ("ref_id", vi(page_id)),
                ("project_id", vi(project_id)),
            ],
        )?;
        title_map.insert(title.clone(), page_id);
        if let Some(parent_title) = page.get("parent_title").and_then(|v| v.as_str()) {
            pending_wiki_parents.push((page_id, parent_title.to_string()));
        }
        n_wiki += 1;
    }
    for (page_id, parent_title) in pending_wiki_parents {
        if let Some(parent_id) = title_map.get(&parent_title) {
            if *parent_id != page_id {
                db.update_partial(
                    "wiki_pages",
                    page_id as u64,
                    &Patch::new().set("parent_id", vi(*parent_id)),
                )
                .map_err(|e| format!("patch wiki parent {page_id}: {e}"))?;
            }
        }
    }

    // ---- propagate source-side wiki deletions ----------
    // Only with --sync-deletes; the stored page (all its versions)
    // must still match its baseline exactly.
    if sync_on && ctx.sync_deletes {
        let src_titles: HashSet<String> = wiki_pages
            .iter()
            .map(|p| p.str_or("title", ""))
            .filter(|t| !t.is_empty())
            .collect();
        for title in sync_state.keys_of("wiki") {
            if src_titles.contains(&title) {
                continue;
            }
            let entry = sync_state.get("wiki", &title).unwrap().clone();
            let page_row = db
                .scan("wiki_pages")
                .map_err(|e| format!("scan wiki_pages: {e}"))?
                .iter()
                .find(|r| {
                    r.rowid as i64 == entry.dest_id
                        && cell_int(r, "wiki_pages", "project_id") == Some(project_id)
                })
                .cloned();
            let Some(_page_row) = page_row else {
                sync_state.remove("wiki", &title);
                continue;
            };
            let mut dest_versions: Vec<Row> = db
                .scan("wiki_versions")
                .map_err(|e| format!("scan wiki_versions: {e}"))?
                .iter()
                .filter(|r| cell_int(r, "wiki_versions", "page_id") == Some(entry.dest_id))
                .cloned()
                .collect();
            dest_versions.sort_by_key(|r| cell_int(r, "wiki_versions", "version").unwrap_or(0));
            let dest_parts: Vec<(String, i64, String, i64)> = dest_versions
                .iter()
                .map(|r| {
                    (
                        cell_text(r, "wiki_versions", "body"),
                        cell_int(r, "wiki_versions", "author_id").unwrap_or(0),
                        cell_text(r, "wiki_versions", "comment"),
                        cell_int(r, "wiki_versions", "created_at").unwrap_or(0),
                    )
                })
                .collect();
            if wiki_hash(&dest_parts) != entry.hash {
                sync_conflicts.push(conflict_obj(
                    "wiki",
                    &title,
                    CONFLICT_LOCAL_EDIT_DELETE,
                ));
                continue;
            }
            for r in &dest_versions {
                del(db, "wiki_versions", r.rowid as i64)?;
            }
            delete_search_doc(db, "wiki", entry.dest_id)?;
            del(db, "wiki_pages", entry.dest_id)?;
            sync_state.remove("wiki", &title);
            n_wiki_deleted += 1;
        }
    }

    // ---- pull requests ------------------------------------------------------
    // Branch-missing policy: a pull request
    // is never dropped silently just because its branch is not in the
    // mirror.
    // - A MERGED pull request is imported as a record even when its
    //   source (or target) branch is gone: the branch is normally
    //   deleted after the merge, the merge itself is history, and the
    //   branch names survive as plain text on the record.  These are
    //   listed in the report under
    //   "pull_requests_merged_without_branch" and in the warnings.
    // - An open/closed pull request with a missing branch is still
    //   skipped (an open PR without its branch cannot be displayed or
    //   merged), but every skip is listed in the report under
    //   "pull_requests_skipped_detail" with its reason.
    // - When the project has no repository at all, every pull request
    //   is skipped and listed the same way.
    let pulls_doc = load_json_opt(&pdir.join("pulls.json")).unwrap_or(J::Arr(vec![]));
    let pulls = pulls_doc.as_arr().cloned().unwrap_or_default();
    let (mut n_pulls, mut n_pulls_skipped, mut n_pulls_existing) = (0i64, 0i64, 0i64);
    let mut pulls_skipped_detail: Vec<J> = Vec::new();
    let mut pulls_merged_without_branch: Vec<J> = Vec::new();
    if let (Some(rid), Some(rdir)) = (repo_id, &repo_dir) {
        let mut used_pr: HashSet<i64> = db
            .scan("pull_requests")
            .map_err(|e| format!("scan pull_requests: {e}"))?
            .iter()
            .filter(|r| cell_int(r, "pull_requests", "repository_id") == Some(rid))
            .filter_map(|r| cell_int(r, "pull_requests", "number"))
            .collect();
        // Numbers that were already stored before this run
        // (incremental mode): those PRs are left untouched instead of
        // being imported a second time under a fresh number.
        let preexisting_pr_numbers: HashSet<i64> = used_pr.clone();
        // The same pre-existing PRs with their full rows, for the
        // Sync content comparison.
        let preexisting_pr_rows: HashMap<i64, Row> = db
            .scan("pull_requests")
            .map_err(|e| format!("scan pull_requests: {e}"))?
            .iter()
            .filter(|r| cell_int(r, "pull_requests", "repository_id") == Some(rid))
            .filter_map(|r| {
                cell_int(r, "pull_requests", "number").map(|n| (n, r.clone()))
            })
            .collect();
        for pull in &pulls {
            let source_branch = pull.str_or("source_branch", "");
            let target_branch = pull.str_or("target_branch", "");
            let status = match pull.str_or("status", "opened").as_str() {
                "merged" => "merged",
                "closed" => "closed",
                _ => "open",
            };
            let source_number = pull.get("number").and_then(|v| v.as_i64()).unwrap_or(0);
            if source_number > 0 && preexisting_pr_numbers.contains(&source_number) {
                n_pulls_existing += 1;
                // Propagate a source-side update of the
                // stored PR (only with --sync-updates), under the
                // same three-hash rule as issues.
                if sync_on && ctx.sync_updates {
                    if let Some(dst_row) = preexisting_pr_rows.get(&source_number) {
                        let p_author = ctx
                            .users
                            .ensure(db, pull.get("author"), None)
                            .unwrap_or(owner_id);
                        let p_merged_by = ctx.users.ensure(db, pull.get("merged_by"), None);
                        let p_merged_at = pull
                            .get("merged_at")
                            .and_then(|v| v.as_str())
                            .and_then(parse_iso);
                        let p_method = match pull.get("merge_method").and_then(|v| v.as_str()) {
                            Some("merge") => Some("merge"),
                            Some("squash") => Some("squash"),
                            _ => None,
                        };
                        let src_hash = pr_hash(
                            &source_branch,
                            &target_branch,
                            &pull.str_or("title", ""),
                            &pull.str_or("body", ""),
                            status,
                            p_author,
                            p_merged_by,
                            p_merged_at,
                            p_method,
                        );
                        let dst_method = {
                            let s = cell_text(dst_row, "pull_requests", "merge_method");
                            if s.is_empty() { None } else { Some(s) }
                        };
                        let dst_hash = pr_hash(
                            &cell_text(dst_row, "pull_requests", "source_branch"),
                            &cell_text(dst_row, "pull_requests", "target_branch"),
                            &cell_text(dst_row, "pull_requests", "title"),
                            &cell_text(dst_row, "pull_requests", "body"),
                            &cell_text(dst_row, "pull_requests", "status"),
                            cell_int(dst_row, "pull_requests", "author_id").unwrap_or(0),
                            cell_int(dst_row, "pull_requests", "merged_by"),
                            cell_int(dst_row, "pull_requests", "merged_at"),
                            dst_method.as_deref(),
                        );
                        let key_s = source_number.to_string();
                        let pr_row_id = dst_row.rowid as i64;
                        match sync_state.get("pull", &key_s).map(|b| b.hash.clone()) {
                            Some(base) if base == dst_hash => {
                                if src_hash != base {
                                    let p_created = iso_or(
                                        jstr(pull, "created_at").as_deref(),
                                        project_created,
                                    );
                                    db.update_partial(
                                        "pull_requests",
                                        dst_row.rowid,
                                        &Patch::new()
                                            .set("source_branch", vt(&source_branch))
                                            .set("target_branch", vt(&target_branch))
                                            .set("title", vt(&pull.str_or("title", "")))
                                            .set("body", vt(&pull.str_or("body", "")))
                                            .set("status", vt(status))
                                            .set("author_id", vi(p_author))
                                            .set("merged_by", voi(p_merged_by))
                                            .set("merged_at", voi(p_merged_at))
                                            .set("merge_method", vot(p_method))
                                            .set(
                                                "updated_at",
                                                vi(iso_or(
                                                    jstr(pull, "updated_at").as_deref(),
                                                    p_created,
                                                )),
                                            ),
                                    )
                                    .map_err(|e| format!("sync PR #{source_number}: {e}"))?;
                                    sync_state.set("pull", &key_s, pr_row_id, src_hash);
                                    n_pulls_updated += 1;
                                }
                            }
                            Some(_) => {
                                if src_hash == dst_hash {
                                    sync_state.set("pull", &key_s, pr_row_id, src_hash);
                                } else {
                                    sync_conflicts.push(conflict_obj(
                                        "pull",
                                        &key_s,
                                        CONFLICT_LOCAL_EDIT,
                                    ));
                                }
                            }
                            None => {
                                if src_hash == dst_hash {
                                    sync_state.set("pull", &key_s, pr_row_id, src_hash);
                                } else {
                                    sync_conflicts.push(conflict_obj(
                                        "pull",
                                        &key_s,
                                        CONFLICT_NO_BASELINE,
                                    ));
                                }
                            }
                        }
                    }
                }
                continue;
            }
            let source_missing =
                source_branch.is_empty() || !git_branch_exists(rdir, &source_branch);
            let target_missing =
                !target_branch.is_empty() && !git_branch_exists(rdir, &target_branch);
            if source_missing || target_missing {
                if status == "merged" && !source_branch.is_empty() {
                    let missing = match (source_missing, target_missing) {
                        (true, true) => "source and target branches",
                        (true, false) => "source branch",
                        _ => "target branch",
                    };
                    pulls_merged_without_branch.push(report_obj(vec![
                        ("number", jnum(source_number)),
                        ("title", J::Str(pull.str_or("title", ""))),
                        ("source_branch", J::Str(source_branch.clone())),
                        ("target_branch", J::Str(target_branch.clone())),
                        ("missing", J::Str(missing.into())),
                    ]));
                    ctx.warnings.push(format!(
                        "project {key}: merged PR #{source_number} imported as a record although its {missing} is not in the mirror"
                    ));
                    // Fall through and import the record.
                } else {
                    let reason = if source_branch.is_empty() {
                        "source branch is empty"
                    } else if source_missing && target_missing {
                        "source and target branches are not in the mirror"
                    } else if source_missing {
                        "source branch is not in the mirror"
                    } else {
                        "target branch is not in the mirror"
                    };
                    n_pulls_skipped += 1;
                    pulls_skipped_detail.push(report_obj(vec![
                        ("number", jnum(source_number)),
                        ("title", J::Str(pull.str_or("title", ""))),
                        ("source_branch", J::Str(source_branch.clone())),
                        ("target_branch", J::Str(target_branch.clone())),
                        ("status", J::Str(status.into())),
                        ("reason", J::Str(reason.into())),
                    ]));
                    continue;
                }
            }
            let author_id = ctx
                .users
                .ensure(db, pull.get("author"), None)
                .unwrap_or(owner_id);
            let merged_by = ctx.users.ensure(db, pull.get("merged_by"), None);
            let merged_at = pull
                .get("merged_at")
                .and_then(|v| v.as_str())
                .and_then(parse_iso);
            let method = match pull.get("merge_method").and_then(|v| v.as_str()) {
                Some("merge") => Some("merge"),
                Some("squash") => Some("squash"),
                _ => None,
            };
            let number = if source_number > 0 && !used_pr.contains(&source_number) {
                source_number
            } else {
                used_pr.iter().max().copied().unwrap_or(0) + 1
            };
            used_pr.insert(number);
            let created = iso_or(jstr(pull, "created_at").as_deref(), project_created);
            let pr_id = ins(
                db,
                "pull_requests",
                &[
                    ("repository_id", vi(rid)),
                    ("number", vi(number)),
                    ("source_branch", vt(&source_branch)),
                    ("target_branch", vt(&target_branch)),
                    ("title", vt(&pull.str_or("title", ""))),
                    ("body", vt(&pull.str_or("body", ""))),
                    ("status", vt(status)),
                    ("author_id", vi(author_id)),
                    ("merged_by", voi(merged_by)),
                    ("merged_at", voi(merged_at)),
                    ("merge_method", vot(method)),
                    ("created_at", vi(created)),
                    ("updated_at", vi(iso_or(jstr(pull, "updated_at").as_deref(), created))),
                ],
            )?;
            if source_number > 0 {
                sync_state.set(
                    "pull",
                    &source_number.to_string(),
                    pr_id,
                    pr_hash(
                        &source_branch,
                        &target_branch,
                        &pull.str_or("title", ""),
                        &pull.str_or("body", ""),
                        status,
                        author_id,
                        merged_by,
                        merged_at,
                        method,
                    ),
                );
            }
            if let Some(comments) = pull.get("comments").and_then(|v| v.as_arr()) {
                for comment in comments {
                    let cuid = ctx
                        .users
                        .ensure(db, comment.get("user"), None)
                        .unwrap_or(author_id);
                    let kind = match comment.str_or("kind", "comment").as_str() {
                        "approve" => "approve",
                        "request_changes" => "request_changes",
                        _ => "comment",
                    };
                    ins(
                        db,
                        "pr_comments",
                        &[
                            ("pr_id", vi(pr_id)),
                            ("user_id", vi(cuid)),
                            ("path", Value::Null),
                            ("line", Value::Null),
                            ("kind", vt(kind)),
                            ("body", vt(&comment.str_or("body", ""))),
                            (
                                "created_at",
                                vi(iso_or(jstr(comment, "created_at").as_deref(), created)),
                            ),
                        ],
                    )?;
                }
            }
            n_pulls += 1;
        }
        // ---- propagate source-side PR deletions -------
        // Only with --sync-deletes; the stored PR must still match
        // its baseline exactly. Its comments go with it.
        if sync_on && ctx.sync_deletes {
            let src_pr_numbers: HashSet<i64> = pulls
                .iter()
                .filter_map(|p| p.get("number").and_then(|v| v.as_i64()))
                .collect();
            for key_s in sync_state.keys_of("pull") {
                let num: i64 = key_s.parse().unwrap_or(0);
                if num <= 0 || src_pr_numbers.contains(&num) {
                    continue;
                }
                let entry = sync_state.get("pull", &key_s).unwrap().clone();
                let row = db
                    .scan("pull_requests")
                    .map_err(|e| format!("scan pull_requests: {e}"))?
                    .iter()
                    .find(|r| {
                        r.rowid as i64 == entry.dest_id
                            && cell_int(r, "pull_requests", "repository_id") == Some(rid)
                    })
                    .cloned();
                let Some(row) = row else {
                    sync_state.remove("pull", &key_s);
                    continue;
                };
                let dst_method = {
                    let s = cell_text(&row, "pull_requests", "merge_method");
                    if s.is_empty() { None } else { Some(s) }
                };
                let dst_hash = pr_hash(
                    &cell_text(&row, "pull_requests", "source_branch"),
                    &cell_text(&row, "pull_requests", "target_branch"),
                    &cell_text(&row, "pull_requests", "title"),
                    &cell_text(&row, "pull_requests", "body"),
                    &cell_text(&row, "pull_requests", "status"),
                    cell_int(&row, "pull_requests", "author_id").unwrap_or(0),
                    cell_int(&row, "pull_requests", "merged_by"),
                    cell_int(&row, "pull_requests", "merged_at"),
                    dst_method.as_deref(),
                );
                if dst_hash != entry.hash {
                    sync_conflicts.push(conflict_obj(
                        "pull",
                        &key_s,
                        CONFLICT_LOCAL_EDIT_DELETE,
                    ));
                    continue;
                }
                for r in db
                    .scan("pr_comments")
                    .map_err(|e| format!("scan pr_comments: {e}"))?
                {
                    if cell_int(&r, "pr_comments", "pr_id") == Some(entry.dest_id) {
                        del(db, "pr_comments", r.rowid as i64)?;
                    }
                }
                for r in db
                    .scan("pr_issue_links")
                    .map_err(|e| format!("scan pr_issue_links: {e}"))?
                {
                    if cell_int(&r, "pr_issue_links", "pr_id") == Some(entry.dest_id) {
                        del(db, "pr_issue_links", r.rowid as i64)?;
                    }
                }
                del(db, "pull_requests", entry.dest_id)?;
                sync_state.remove("pull", &key_s);
                n_pulls_deleted += 1;
            }
        }
    } else {
        // No repository was imported for this project: every pull
        // request is skipped, and each one is listed (never silent).
        for pull in &pulls {
            n_pulls_skipped += 1;
            pulls_skipped_detail.push(report_obj(vec![
                (
                    "number",
                    jnum(pull.get("number").and_then(|v| v.as_i64()).unwrap_or(0)),
                ),
                ("title", J::Str(pull.str_or("title", ""))),
                ("source_branch", J::Str(pull.str_or("source_branch", ""))),
                ("target_branch", J::Str(pull.str_or("target_branch", ""))),
                (
                    "status",
                    J::Str(
                        match pull.str_or("status", "opened").as_str() {
                            "merged" => "merged",
                            "closed" => "closed",
                            _ => "open",
                        }
                        .into(),
                    ),
                ),
                (
                    "reason",
                    J::Str("project has no repository in the export".into()),
                ),
            ]));
        }
        if !pulls.is_empty() {
            ctx.warnings.push(format!(
                "project {key}: {} pull request(s) skipped: the project has no repository in the export",
                pulls.len()
            ));
        }
    }

    // ---- knowledge base -----------------------------------------------------
    let mut extra: Vec<(&str, J)> = Vec::new();
    if let Some(kb) = load_json_opt(&pdir.join("kb.json")) {
        match import_kb(db, ctx, project_id, owner_id, project_created, &kb, incremental) {
            Ok(kb_report) => {
                println!(
                    "  KB imported for project {key}: {} categories, {} articles",
                    kb_report
                        .get("categories")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0),
                    kb_report
                        .get("articles")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                );
                extra.push(("kb", kb_report));
            }
            Err(e) => {
                ctx.warnings
                    .push(format!("project {key}: KB import failed: {e}"));
                extra.push((
                    "kb",
                    report_obj(vec![
                        ("status", J::Str("error".into())),
                        ("reason", J::Str(e)),
                    ]),
                ));
            }
        }
    }

    let mut pairs: Vec<(&str, J)> = vec![
        ("status", J::Str("imported".into())),
        (
            "mode",
            J::Str(
                match mode {
                    ImportMode::Fresh => "fresh",
                    ImportMode::Incremental => "incremental",
                    ImportMode::IntoExisting => "into_existing",
                }
                .into(),
            ),
        ),
        ("members", jnum(member_count)),
        ("issues", jnum(n_issues)),
        ("issues_existing", jnum(n_issues_existing)),
        ("issues_updated", jnum(updated_issues.len() as i64)),
        ("issues_deleted", jnum(n_issues_deleted)),
        ("journals", jnum(n_journals)),
        ("journals_appended", jnum(n_journals_appended)),
        ("journals_updated", jnum(n_journals_updated)),
        ("journals_deleted", jnum(n_journals_deleted)),
        ("time_entries", jnum(n_time)),
        ("time_entries_appended", jnum(n_time_appended)),
        ("time_entries_updated", jnum(n_time_updated)),
        ("time_entries_deleted", jnum(n_time_deleted)),
        ("wiki_updated", jnum(n_wiki_updated)),
        ("wiki_deleted", jnum(n_wiki_deleted)),
        ("pull_requests_updated", jnum(n_pulls_updated)),
        ("pull_requests_deleted", jnum(n_pulls_deleted)),
        ("sync_conflicts", J::Arr(sync_conflicts)),
        ("issues_renumbered", jnum(n_renumbered)),
        ("issues_renumbered_detail", J::Arr(renumbered_detail)),
        ("wiki_pages", jnum(n_wiki)),
        ("pull_requests", jnum(n_pulls)),
        ("pull_requests_existing", jnum(n_pulls_existing)),
        ("pull_requests_skipped", jnum(n_pulls_skipped)),
        ("pull_requests_skipped_detail", J::Arr(pulls_skipped_detail)),
        (
            "pull_requests_merged_without_branch",
            J::Arr(pulls_merged_without_branch),
        ),
        (
            "repo",
            repo_name.map(J::Str).unwrap_or(J::Null),
        ),
    ];
    if mode == ImportMode::IntoExisting {
        pairs.push(("source_key", J::Str(source_key.to_string())));
        pairs.push(("target_key", J::Str(key.to_string())));
    }
    pairs.extend(extra);
    // Hand the updated baseline to the caller, which persists it
    // only after this project's batch has committed (a rolled-back
    // project must not leave a baseline describing rows that do
    // not exist).
    ctx.sync_pending = Some((key.to_string(), sync_state));
    Ok(report_obj(pairs))
}

/// Resync the in-memory caches after a batch was rolled back.
///
/// A rolled-back batch leaves `Users` / `Workflow` holding rowids that
/// no longer exist, and `Users::created` / `warnings` may describe
/// work that was discarded.  Truncate the bookkeeping to the snapshot
/// taken before the batch and rebuild the id maps from the database
/// (the source-id map is rebuilt lazily by `Users::ensure`, which
/// re-registers ids as references are seen again).
fn resync_after_rollback(
    db: &mut Db,
    ctx: &mut Ctx,
    created_snapshot: usize,
    warnings_snapshot: usize,
) {
    ctx.users.created.truncate(created_snapshot);
    ctx.users.by_source_id.clear();
    // The rolled-back project's baseline was never committed to
    // disk; drop the in-memory copy too (the caller only persists
    // ctx.sync_pending after a successful batch).
    ctx.sync_pending = None;
    if let Ok(fresh) = Users::load(db, &ctx.users.source_kind.clone()) {
        ctx.users.by_login = fresh.by_login;
    }
    let _ = ctx.wf.reload(db);
    ctx.warnings.truncate(warnings_snapshot);
}

/// Import the work_time.json rows that have an Okuninushi counterpart
/// (wt_holidays -> holidays, wt_daily_memos -> daily_memos) and return
/// (holidays imported, holidays skipped, memos imported, memos
/// skipped).  Runs inside the caller's batch: the
/// per-row skip/error behaviour is unchanged, only the fsync grouping.
fn import_work_time_tail(
    db: &mut (dyn Store + '_),
    ctx: &mut Ctx,
    holiday_rows: &[J],
    memo_rows: &[J],
) -> (usize, usize, usize, usize) {
    // wt_holidays supplies the site holiday calendar.
    // Only active rows are imported. The date
    // sits under "holiday" in the plugin's canonical schema and
    // under "day" in a fork variant; rows with deleted_on set
    // are soft-deleted and not holidays. The plugin has no name
    // column, so imported names start empty. A date that is
    // already registered in the target (by hand or by an API
    // fetch) is kept as it is — the import only fills gaps.
    let (mut hol_imported, mut hol_skipped) = (0usize, 0usize);
    let existing_scan = if holiday_rows.is_empty() {
        Ok(Vec::new())
    } else {
        db.scan("holidays")
    };
    match existing_scan {
        Err(e) => {
            ctx.warnings
                .push(format!("wt_holidays: could not read the target holiday calendar: {e}"));
            hol_skipped = holiday_rows.len();
        }
        Ok(existing_rows) => {
        let mut existing: HashSet<String> = existing_rows
            .iter()
            .map(|r| cell_text(r, "holidays", "date"))
            .collect();
        let now = now_unix();
        for row in holiday_rows {
            let deleted = matches!(row.get("deleted_on"), Some(J::Str(s)) if !s.trim().is_empty());
            let date = jdate(row, "holiday").or_else(|| jdate(row, "day"));
            let Some(date) = date else {
                hol_skipped += 1;
                continue;
            };
            if deleted || existing.contains(&date) {
                hol_skipped += 1;
                continue;
            }
            let name = row.str_or("name", "");
            match ins(db, "holidays", &[
                ("date", vt(&date)),
                ("name", vt(name.trim())),
                ("source", vt("import")),
                ("created_at", vi(now)),
                ("updated_at", vi(now)),
            ]) {
                Ok(_) => {
                    existing.insert(date);
                    hol_imported += 1;
                }
                Err(e) => {
                    ctx.warnings
                        .push(format!("wt_holidays {date}: import failed: {e}"));
                    hol_skipped += 1;
                }
            }
        }
        if !holiday_rows.is_empty() {
            println!(
                "work_time: imported {hol_imported} wt_holidays rows into the holiday calendar ({hol_skipped} skipped)"
            );
        }
        }
    }
    // wt_daily_memos supplies the notes shown on the timesheet.
    // The `daily_memos` table receives only
    // rows whose author was part of the migration — the plugin
    // rows carry only the Redmine user id, resolved through the
    // user map's source-id index. Rows with an unknown author,
    // an invalid date or an empty memo are skipped, as is a
    // (user, date) pair that already has a memo — the import
    // only fills gaps, like wt_holidays.
    let (mut memo_imported, mut memo_skipped) = (0usize, 0usize);
    if !memo_rows.is_empty() {
        match db.scan("daily_memos") {
            Err(e) => {
                ctx.warnings
                    .push(format!("wt_daily_memos: could not read the target memos: {e}"));
                memo_skipped = memo_rows.len();
            }
            Ok(existing_rows) => {
                let mut existing: HashSet<(i64, String)> = existing_rows
                    .iter()
                    .filter_map(|r| {
                        cell_int(r, "daily_memos", "user_id")
                            .map(|uid| (uid, cell_text(r, "daily_memos", "date")))
                    })
                    .collect();
                let now = now_unix();
                for row in memo_rows {
                    let memo = row.str_or("memo", "");
                    let memo = memo.trim();
                    let resolved = row
                        .get("user_id")
                        .and_then(|v| v.as_i64())
                        .and_then(|sid| ctx.users.by_source_id.get(&sid).copied());
                    let date = jdate(row, "day");
                    let (Some(uid), Some(date)) = (resolved, date) else {
                        memo_skipped += 1;
                        continue;
                    };
                    if memo.is_empty() || existing.contains(&(uid, date.clone())) {
                        memo_skipped += 1;
                        continue;
                    }
                    match ins(db, "daily_memos", &[
                        ("user_id", vi(uid)),
                        ("date", vt(&date)),
                        ("memo", vt(memo)),
                        ("created_at", vi(now)),
                        ("updated_at", vi(now)),
                    ]) {
                        Ok(_) => {
                            existing.insert((uid, date));
                            memo_imported += 1;
                        }
                        Err(e) => {
                            ctx.warnings.push(format!(
                                "wt_daily_memos {date} (user {uid}): import failed: {e}"
                            ));
                            memo_skipped += 1;
                        }
                    }
                }
            }
        }
        println!(
            "work_time: imported {memo_imported} wt_daily_memos rows into the daily memos ({memo_skipped} skipped)"
        );
    }
    (hol_imported, hol_skipped, memo_imported, memo_skipped)
}

// ===========================================================================
// main
// ===========================================================================

const USAGE: &str = "usage: mikazuchi-import <export-dir> <data-dir> [--mapping FILE] [--force] [--incremental [--sync-updates] [--sync-deletes]] [--owner LOGIN] [--kb-project KEY] [--project-map SOURCE=TARGET ...] [--report FILE]";

fn run() -> Result<i32, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut positional: Vec<String> = Vec::new();
    let mut mapping_file: Option<PathBuf> = None;
    let mut report_file: Option<PathBuf> = None;
    let mut owner_override: Option<String> = None;
    let mut kb_project: Option<String> = None;
    let mut project_map: HashMap<String, String> = HashMap::new();
    let mut force = false;
    let mut incremental = false;
    let mut sync_updates = false;
    let mut sync_deletes = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--force" => force = true,
            "--incremental" => incremental = true,
            // Opt-in propagation of
            // source-side updates / deletions during an incremental
            // merge. Both default to off (append-only stays the
            // default); --sync is the shorthand for both.
            "--sync-updates" => sync_updates = true,
            "--sync-deletes" => sync_deletes = true,
            "--sync" => {
                sync_updates = true;
                sync_deletes = true;
            }
            "--mapping" => {
                i += 1;
                mapping_file = Some(PathBuf::from(args.get(i).ok_or(USAGE)?));
            }
            "--report" => {
                i += 1;
                report_file = Some(PathBuf::from(args.get(i).ok_or(USAGE)?));
            }
            "--owner" => {
                i += 1;
                owner_override = Some(args.get(i).ok_or(USAGE)?.clone());
            }
            "--kb-project" => {
                i += 1;
                kb_project = Some(args.get(i).ok_or(USAGE)?.clone());
            }
            "--project-map" => {
                i += 1;
                let raw = args.get(i).ok_or(USAGE)?.clone();
                let Some((src, dst)) = raw.split_once('=') else {
                    return Err(format!(
                        "--project-map expects SOURCE=TARGET, got: {raw}"
                    ));
                };
                if !valid_slug(src) || !valid_slug(dst) {
                    return Err(format!(
                        "--project-map expects valid project keys as SOURCE=TARGET, got: {raw}"
                    ));
                }
                if let Some(prev) = project_map.get(src) {
                    if prev != dst {
                        return Err(format!(
                            "--project-map maps {src} to both {prev} and {dst}"
                        ));
                    }
                }
                project_map.insert(src.to_string(), dst.to_string());
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(0);
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }
    if positional.len() != 2 {
        return Err(USAGE.to_string());
    }
    let export_dir = PathBuf::from(&positional[0]);
    let data_dir = PathBuf::from(&positional[1]);
    if !export_dir.is_dir() {
        return Err(format!("export dir not found: {}", export_dir.display()));
    }

    let manifest = load_json_opt(&export_dir.join("manifest.json")).unwrap_or(J::Null);
    let source_kind = manifest.str_or("source", "unknown");
    let mapping = Mapping::load(mapping_file.as_deref())?;

    // ---- discover projects -------------------------------------------------
    let projects_root = export_dir.join("projects");
    let mut project_dirs: Vec<PathBuf> = Vec::new();
    if projects_root.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&projects_root)
            .map_err(|e| format!("read {}: {e}", projects_root.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        entries.sort();
        project_dirs.append(&mut entries);
    }
    struct ProjectInput {
        dir: PathBuf,
        doc: J,
        key: String,
    }
    let mut inputs: Vec<ProjectInput> = Vec::new();
    for dir in project_dirs {
        let doc = load_json_file(&dir.join("project.json"))?;
        let raw_key = doc.str_or("key", "");
        let key = if valid_slug(&raw_key) {
            raw_key
        } else {
            sanitise_slug(&raw_key, "-proj")
        };
        inputs.push(ProjectInput { dir, doc, key });
    }
    if inputs.is_empty() {
        return Err("no projects found in export (projects/<key>/project.json)".into());
    }

    // ---- server lock ----------------------------------------------------------
    match lock_state(&data_dir) {
        LockState::Live(pid) => {
            eprintln!(
                "error: okuninushi appears to be running (lock pid {pid} in {}); stop the server before importing",
                data_dir.display()
            );
            return Ok(1);
        }
        LockState::Unverifiable => {
            eprintln!(
                "error: {} exists but its pid cannot be verified; refusing to import (stop the server, or remove the stale lock if you are sure)",
                data_dir.join("okuninushi.lock").display()
            );
            return Ok(1);
        }
        LockState::Absent | LockState::Stale => {}
    }

    // ---- open the database and preflight key conflicts -------------------------
    std::fs::create_dir_all(&data_dir).map_err(|e| format!("create {}: {e}", data_dir.display()))?;
    let db_path = data_dir.join("okuninushi.db");
    let db_existed = db_path.exists();
    let mut db = Db::open(&db_path).map_err(|e| format!("open {}: {e}", db_path.display()))?;
    let existing_keys: HashSet<String> = if db_existed && db.table_names().iter().any(|t| t == "projects") {
        db.scan("projects")
            .map_err(|e| format!("scan projects: {e}"))?
            .iter()
            .map(|r| cell_text(r, "projects", "key"))
            .collect()
    } else {
        HashSet::new()
    };
    // An export project named by --project-map is merged into its
    // target instead of being created under its own key, so its own
    // key existing in the target is not a conflict for it.  A map
    // entry naming the project itself is a no-op (the normal rules
    // for that key apply).
    let mapped_target = |key: &str| -> Option<String> {
        project_map
            .get(key)
            .filter(|t| t.as_str() != key)
            .cloned()
    };
    let conflicts: Vec<String> = inputs
        .iter()
        .filter(|p| mapped_target(&p.key).is_none() && existing_keys.contains(&p.key))
        .map(|p| p.key.clone())
        .collect();
    if !conflicts.is_empty() && !force && !incremental {
        eprintln!(
            "error: project key(s) already exist in the target: {}",
            conflicts.join(", ")
        );
        eprintln!("nothing was imported. Re-run with --force to skip the conflicting projects and import the rest,");
        eprintln!("or with --incremental to append only what is new in the export to the existing projects");
        eprintln!("(append-only by default: new issues / PRs / wiki pages / KB articles are added, new journals and");
        eprintln!("time entries are appended to existing issues; existing rows are never updated or deleted.");
        eprintln!("Add --sync-updates / --sync-deletes to also propagate source-side changes and deletions");
        eprintln!("to rows that have not been edited locally since the import; conflicts are reported, never overwritten).");
        eprintln!("Or re-run with --project-map SOURCE=TARGET to merge an export project into the existing");
        eprintln!("project TARGET instead of creating it under its own key.");
        return Ok(1);
    }

    ensure_schema(&db)?;
    let wf = Workflow::load_or_seed(&mut db)?;
    let mut users = Users::load(&db, &source_kind)?;

    // ---- users.json ---------------------------------------------------------
    // One batch for the whole pass: a single fsync
    // instead of one per created user.
    let mut users_json_count = 0i64;
    if let Some(users_doc) = load_json_opt(&export_dir.join("users.json")) {
        if let Some(list) = users_doc.as_arr() {
            users_json_count = list.len() as i64;
            db.batch(|b| {
                for entry in list {
                    let email = entry.get("email").and_then(|v| v.as_str());
                    users.ensure(b, Some(entry), email);
                }
                Ok::<(), omoikane::Error>(())
            })
            .map_err(|e| format!("commit users batch: {e}"))?;
        }
    }
    // ---- projects --------------------------------------------------------------
    let mut ctx = Ctx {
        users,
        wf,
        mapping: &mapping,
        export_dir: &export_dir,
        data_dir: &data_dir,
        owner_override,
        warnings: Vec::new(),
        sync_updates,
        sync_deletes,
        sync_pending: None,
    };
    let mut project_reports: Vec<(String, J)> = Vec::new();
    // Keys that exist in the target as this run proceeds: a mapped
    // project may target a project an earlier input of the SAME
    // export creates, so mapped projects run after all unmapped
    // ones and existence is judged at their turn, not up front.
    let mut live_keys: HashSet<String> = existing_keys.clone();
    let ordered: Vec<&ProjectInput> = inputs
        .iter()
        .filter(|p| mapped_target(&p.key).is_none())
        .chain(inputs.iter().filter(|p| mapped_target(&p.key).is_some()))
        .collect();
    for input in ordered {
        // A mapped project merges into its target when the target
        // exists; when it does not, the project is skipped with a
        // reason (never silently created under either key).
        let target_key = mapped_target(&input.key);
        if let Some(target) = &target_key {
            if !live_keys.contains(target) {
                println!(
                    "project {}: SKIPPED (mapped target {target} does not exist)",
                    input.key
                );
                ctx.warnings.push(format!(
                    "project {}: --project-map target {target} does not exist in the target; skipped",
                    input.key
                ));
                project_reports.push((
                    input.key.clone(),
                    report_obj(vec![
                        ("status", J::Str("skipped_error".into())),
                        (
                            "reason",
                            J::Str(format!(
                                "mapped target project '{target}' does not exist in the target"
                            )),
                        ),
                        ("source_key", J::Str(input.key.clone())),
                        ("target_key", J::Str(target.clone())),
                    ]),
                ));
                continue;
            }
        }
        if target_key.is_none() && conflicts.contains(&input.key) && !incremental {
            println!("project {}: SKIPPED (key already exists; --force)", input.key);
            project_reports.push((
                input.key.clone(),
                report_obj(vec![
                    ("status", J::Str("skipped_conflict".into())),
                    (
                        "reason",
                        J::Str("project key already exists in the target".into()),
                    ),
                ]),
            ));
            continue;
        }
        // With --incremental, a conflicting project is merged into
        // (append-only) instead of skipped; --incremental wins over
        // --force for conflicting projects.
        let (mode, effective_key) = match &target_key {
            Some(target) => (ImportMode::IntoExisting, target.clone()),
            None if conflicts.contains(&input.key) => {
                (ImportMode::Incremental, input.key.clone())
            }
            None => (ImportMode::Fresh, input.key.clone()),
        };
        println!(
            "project {}: importing{}...",
            input.key,
            match mode {
                ImportMode::Incremental => " (incremental)",
                ImportMode::IntoExisting => " (into existing project)",
                ImportMode::Fresh => "",
            }
        );
        // Each project imports as ONE batch: all of its
        // rows are appended together with a single fsync, and a failure
        // anywhere rolls the whole project back instead of leaving a
        // half-imported project behind.
        let created_snapshot = ctx.users.created.len();
        let warnings_snapshot = ctx.warnings.len();
        let outcome = db.batch(|b| {
            import_project(b, &mut ctx, &input.dir, &input.doc, &effective_key, &input.key, mode)
                .map_err(omoikane::Error::Query)
        });
        match outcome {
            Ok(report) => {
                // The batch committed: persist the sync baseline
                // the import produced. A failure here is
                // a warning, not a failed import — the data is in;
                // only future sync runs lose their reference point
                // for the rows whose baseline could not be saved.
                if let Some((k, st)) = ctx.sync_pending.take() {
                    if let Err(e) = save_sync_state(&data_dir, &k, &st) {
                        ctx.warnings.push(format!(
                            "project {k}: could not save the sync baseline: {e}"
                        ));
                    }
                }
                println!(
                    "project {}: {}",
                    input.key,
                    report.str_or("status", "?")
                );
                if report.str_or("status", "") == "imported" {
                    live_keys.insert(effective_key.clone());
                }
                project_reports.push((input.key.clone(), report));
            }
            Err(e) => {
                let e = e.to_string();
                resync_after_rollback(&mut db, &mut ctx, created_snapshot, warnings_snapshot);
                ctx.warnings.push(format!(
                    "project {}: import failed; the whole project was rolled back: {e}",
                    input.key
                ));
                eprintln!("project {}: FAILED: {e}", input.key);
                project_reports.push((
                    input.key.clone(),
                    report_obj(vec![
                        ("status", J::Str("error".into())),
                        ("reason", J::Str(e)),
                    ]),
                ));
            }
        }
    }

    // Map entries that named no project in this export are almost
    // certainly a typo in the source key; say so instead of letting
    // the operator believe a merge happened.
    {
        let mut unused: Vec<(&String, &String)> = project_map
            .iter()
            .filter(|(src, dst)| src != dst && !inputs.iter().any(|p| &p.key == *src))
            .collect();
        unused.sort();
        for (src, dst) in unused {
            ctx.warnings.push(format!(
                "--project-map {src}={dst} did not match any project in the export; ignored"
            ));
        }
    }

    // ---- KB global (project unknown) + work_time accounting ----------------------
    let mut tail: Vec<(&str, J)> = Vec::new();
    if let Some(kb_global) = load_json_opt(&export_dir.join("kb_global.json")) {
        let n_cat = kb_global
            .get("categories")
            .and_then(|v| v.as_arr())
            .map(|a| a.len())
            .unwrap_or(0);
        let n_art = kb_global
            .get("articles")
            .and_then(|v| v.as_arr())
            .map(|a| a.len())
            .unwrap_or(0);
        if n_cat + n_art > 0 {
            let target = kb_project.as_deref().and_then(|key| {
                db.scan("projects")
                    .ok()?
                    .iter()
                    .find(|r| cell_text(r, "projects", "key") == key)
                    .map(|r| {
                        (
                            r.rowid as i64,
                            cell_int(r, "projects", "owner_id").unwrap_or(0),
                            cell_int(r, "projects", "created_at").unwrap_or(0),
                        )
                    })
            });
            match (kb_project.as_deref(), target) {
                (Some(key), Some((pid, powner, pcreated))) => {
                    let created_snapshot = ctx.users.created.len();
                    let warnings_snapshot = ctx.warnings.len();
                    let outcome = db.batch(|b| {
                        import_kb(b, &mut ctx, pid, powner, pcreated, &kb_global, incremental)
                            .map_err(omoikane::Error::Query)
                    });
                    match outcome {
                        Ok(mut kb_report) => {
                            if let J::Obj(pairs) = &mut kb_report {
                                pairs.push(("project".into(), J::Str(key.to_string())));
                            }
                            println!(
                                "kb_global: imported into project {key} ({n_cat} categories, {n_art} articles)"
                            );
                            tail.push(("kb_global", kb_report));
                        }
                        Err(e) => {
                            let e = e.to_string();
                            resync_after_rollback(
                                &mut db,
                                &mut ctx,
                                created_snapshot,
                                warnings_snapshot,
                            );
                            ctx.warnings
                                .push(format!("kb_global import failed: {e}"));
                            tail.push((
                                "kb_global",
                                report_obj(vec![
                                    ("status", J::Str("error".into())),
                                    ("reason", J::Str(e)),
                                ]),
                            ));
                        }
                    }
                }
                (Some(key), None) => {
                    println!(
                        "note: kb_global.json holds {n_cat} categories / {n_art} articles, but --kb-project '{key}' was not found in the target; not imported"
                    );
                    tail.push((
                        "kb_global",
                        report_obj(vec![
                            ("status", J::Str("pending_project_assignment".into())),
                            (
                                "reason",
                                J::Str(format!("--kb-project '{key}' not found in the target")),
                            ),
                            ("categories", jnum(n_cat as i64)),
                            ("articles", jnum(n_art as i64)),
                        ]),
                    ));
                }
                (None, _) => {
                    println!(
                        "note: kb_global.json holds {n_cat} categories / {n_art} articles without a project; re-run with --kb-project KEY to import them somewhere"
                    );
                    tail.push((
                        "kb_global",
                        report_obj(vec![
                            ("status", J::Str("pending_project_assignment".into())),
                            ("categories", jnum(n_cat as i64)),
                            ("articles", jnum(n_art as i64)),
                        ]),
                    ));
                }
            }
        }
    }
    if let Some(wt) = load_json_opt(&export_dir.join("work_time.json")) {
        let mut counts: Vec<(String, J)> = Vec::new();
        let mut holiday_rows: Vec<J> = Vec::new();
        let mut memo_rows: Vec<J> = Vec::new();
        if let Some(tables) = wt.get("tables") {
            if let J::Obj(pairs) = tables {
                for (name, rows) in pairs {
                    let n = rows.as_arr().map(|a| a.len()).unwrap_or(0);
                    counts.push((name.clone(), jnum(n as i64)));
                    if name == "wt_holidays" {
                        if let Some(arr) = rows.as_arr() {
                            holiday_rows = arr.clone();
                        }
                    }
                    if name == "wt_daily_memos" {
                        if let Some(arr) = rows.as_arr() {
                            memo_rows = arr.clone();
                        }
                    }
                }
            }
        }
        let (hol_imported, hol_skipped, memo_imported, memo_skipped) =
            match db.batch(|b| {
                Ok::<_, omoikane::Error>(import_work_time_tail(
                    b,
                    &mut ctx,
                    &holiday_rows,
                    &memo_rows,
                ))
            }) {
                Ok(counts) => counts,
                Err(e) => {
                    ctx.warnings.push(format!(
                        "work_time tail import failed; the batch was rolled back: {e}"
                    ));
                    (0, holiday_rows.len(), 0, memo_rows.len())
                }
            };
        println!("note: the remaining work_time.json plugin tables are preserved in the export only (no Okuninushi counterpart); counts are in the report");
        tail.push((
            "work_time",
            report_obj(vec![
                ("status", J::Str("preserved_only".into())),
                ("tables", J::Obj(counts)),
                (
                    "holidays",
                    report_obj(vec![
                        ("status", J::Str("imported".into())),
                        ("imported", jnum(hol_imported as i64)),
                        ("skipped", jnum(hol_skipped as i64)),
                    ]),
                ),
                (
                    "daily_memos",
                    report_obj(vec![
                        ("status", J::Str("imported".into())),
                        ("imported", jnum(memo_imported as i64)),
                        ("skipped", jnum(memo_skipped as i64)),
                    ]),
                ),
            ]),
        ));
    }

    // ---- report (contains the created users' passwords; 0600) --------------------
    let created_json: Vec<J> = ctx
        .users
        .created
        .iter()
        .map(|u| {
            report_obj(vec![
                ("login", J::Str(u.login.clone())),
                ("password", J::Str(u.password.clone())),
                (
                    "email",
                    u.email.clone().map(J::Str).unwrap_or(J::Null),
                ),
                (
                    "source_id",
                    u.source_id.map(jnum).unwrap_or(J::Null),
                ),
            ])
        })
        .collect();
    let final_created_count = ctx.users.created.len() as i64;
    let mut report_pairs: Vec<(String, J)> = vec![
        ("tool".into(), J::Str("mikazuchi-import".into())),
        ("imported_at".into(), jnum(now_unix())),
        ("source".into(), J::Str(source_kind.clone())),
        (
            "export_dir".into(),
            J::Str(export_dir.display().to_string()),
        ),
        ("data_dir".into(), J::Str(data_dir.display().to_string())),
        ("users_created".into(), J::Arr(created_json)),
        (
            "users_in_export".into(),
            jnum(users_json_count),
        ),
        (
            "users_created_count".into(),
            jnum(final_created_count),
        ),
        ("projects".into(), J::Obj(project_reports)),
        (
            "warnings".into(),
            J::Arr(ctx.warnings.iter().map(|w| J::Str(w.clone())).collect()),
        ),
    ];
    for (k, v) in tail {
        report_pairs.push((k.to_string(), v));
    }
    let report = J::Obj(report_pairs);
    let report_path = report_file.unwrap_or_else(|| export_dir.join("import-report.json"));
    std::fs::write(&report_path, report.to_json() + "\n")
        .map_err(|e| format!("write report {}: {e}", report_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&report_path, std::fs::Permissions::from_mode(0o600));
    }
    // Aggregated initial-password list:
    // The per-run report above is easy to lose track of across
    // many imports, and runs that only REUSE existing logins carry
    // no passwords at all. Append every created user's credentials
    // to one cumulative file in the data directory (0600), so the
    // operator always has exactly one place to hand out from. A
    // login already listed is never overwritten — its password was
    // set by the run that created it.
    let mut passwords_note = String::new();
    if !ctx.users.created.is_empty() {
        let list_path = data_dir.join("initial-passwords.json");
        let mut entries: Vec<J> = Vec::new();
        if let Ok(text) = std::fs::read_to_string(&list_path) {
            if let Ok(J::Arr(existing)) = JsonParser::parse(&text) {
                entries = existing;
            }
        }
        let known: std::collections::HashSet<String> = entries
            .iter()
            .filter_map(|e| e.get("login").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        let mut added = 0usize;
        for u in &ctx.users.created {
            if known.contains(&u.login) {
                continue;
            }
            entries.push(report_obj(vec![
                ("login", J::Str(u.login.clone())),
                ("password", J::Str(u.password.clone())),
                ("created_at", jnum(now_unix())),
                ("source", J::Str(source_kind.clone())),
            ]));
            added += 1;
        }
        if added > 0 || !list_path.exists() {
            let doc = J::Arr(entries);
            std::fs::write(&list_path, doc.to_json() + "\n")
                .map_err(|e| format!("write password list {}: {e}", list_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &list_path,
                    std::fs::Permissions::from_mode(0o600),
                );
            }
        }
        passwords_note = format!(
            "initial passwords are also collected in {} ({} total entr(ies)); \
             hand them out from there and delete the file when done",
            list_path.display(),
            ctx.users.created.len()
        );
    }
    println!(
        "done. {} user(s) created; their one-time passwords are in the report file: {}",
        final_created_count,
        report_path.display()
    );
    if !passwords_note.is_empty() {
        println!("{passwords_note}");
    }
    println!("keep the report safe and delete it once the passwords are handed out.");
    Ok(0)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}
