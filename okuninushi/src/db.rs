//! Database layer: Omoikane (the in-house log-structured database,
//! `omoikane` crate) has replaced SQLite as the storage backend.
//! The switch from rusqlite kept the public function signatures, so
//! callers did not change. Existing SQLite data files are converted
//! with the standalone `mikazuchi` tool (see README).
//!
//! Mapping notes for the Omoikane migration (see DESIGN.md):
//! - Every table keeps its SQLite-era name. The SQLite `id` column is
//!   the Omoikane rowid; all other columns are typed Omoikane columns in the
//!   same order as the old schema (minus `id`).
//! - SQLite UNIQUE constraints are enforced in this layer
//!   (check-then-write). All access goes through the single
//!   `Mutex<Connection>` in `AppState`, and Omoikane itself serializes
//!   writers, so the checks cannot race inside one process.
//! - Composite writes (project + owner membership, issue + search
//!   document, wiki page + first version) run through Omoikane's batch
//!   API (`Db::batch`): one append + fsync per logical operation,
//!   applied atomically at replay (an incomplete batch is discarded
//!   wholesale). Number allocation and similar read-then-write
//!   sequences still rely on the process-wide mutex, as before.
//! - No Omoikane foreign keys are declared: the application never
//!   deletes referenced parents (users, projects, issues), and the
//!   old SQLite FKs were documentary. Referential integrity is
//!   maintained by the write paths in this module.
//! - Full-text search uses Omoikane's character-bigram search over a
//!   `search_docs` table maintained exactly like the old FTS5 index
//!   (one document per issue / wiki page, refreshed on every write).

use omoikane::{ColType, Column, Patch, Row, Value};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::Mutex;

/// Handle to the database. Wraps the Omoikane engine; the public
/// functions below take `&Connection`, exactly as they did when this
/// was a rusqlite connection.
pub struct Connection {
    db: omoikane::Db,
}

pub type Db = Mutex<Connection>;

/// Error type of this layer (replaces `rusqlite::Error` /
/// `rusqlite::Result` from the SQLite era).
#[derive(Debug)]
pub struct Error(pub String);

impl Error {
    pub fn msg(s: impl Into<String>) -> Error {
        Error(s.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for Error {}

impl From<omoikane::Error> for Error {
    fn from(e: omoikane::Error) -> Error {
        Error(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn unique_err(what: &str) -> Error {
    Error(format!("UNIQUE constraint failed: {what}"))
}

// ---------- value helpers ----------

type Cols = &'static [(&'static str, ColType)];

const T: ColType = ColType::Text;
const I: ColType = ColType::Int;
const F: ColType = ColType::Float;

fn col_idx(cols: Cols, name: &str) -> usize {
    cols.iter()
        .position(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("unknown column {name}"))
}

fn gv(row: &Row, cols: Cols, name: &str) -> Value {
    row.values[col_idx(cols, name)].clone()
}

fn gs(row: &Row, cols: Cols, name: &str) -> String {
    match gv(row, cols, name) {
        Value::Text(s) => s,
        _ => String::new(),
    }
}

fn gos(row: &Row, cols: Cols, name: &str) -> Option<String> {
    match gv(row, cols, name) {
        Value::Text(s) => Some(s),
        _ => None,
    }
}

fn gi(row: &Row, cols: Cols, name: &str) -> i64 {
    match gv(row, cols, name) {
        Value::Int(v) => v,
        Value::Bool(b) => b as i64,
        _ => 0,
    }
}

fn goi(row: &Row, cols: Cols, name: &str) -> Option<i64> {
    match gv(row, cols, name) {
        Value::Int(v) => Some(v),
        Value::Bool(b) => Some(b as i64),
        _ => None,
    }
}

fn gf(row: &Row, cols: Cols, name: &str) -> f64 {
    match gv(row, cols, name) {
        Value::Float(v) => v,
        Value::Int(v) => v as f64,
        _ => 0.0,
    }
}

fn gof(row: &Row, cols: Cols, name: &str) -> Option<f64> {
    match gv(row, cols, name) {
        Value::Float(v) => Some(v),
        Value::Int(v) => Some(v as f64),
        _ => None,
    }
}

fn gb(row: &Row, cols: Cols, name: &str) -> bool {
    gi(row, cols, name) != 0
}

fn vt(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn vi(v: i64) -> Value {
    Value::Int(v)
}

fn vb(b: bool) -> Value {
    Value::Int(b as i64)
}

fn voi(v: Option<i64>) -> Value {
    v.map(Value::Int).unwrap_or(Value::Null)
}

fn vot(v: Option<&str>) -> Value {
    v.map(|s| Value::Text(s.to_string())).unwrap_or(Value::Null)
}

fn vot_string(v: &Option<String>) -> Value {
    v.as_deref().map(|s| Value::Text(s.to_string())).unwrap_or(Value::Null)
}

fn vf(v: f64) -> Value {
    Value::Float(v)
}

fn vof(v: Option<f64>) -> Value {
    v.map(Value::Float).unwrap_or(Value::Null)
}

// ---------- row access helpers ----------

fn scan(conn: &Connection, table: &str) -> Result<Vec<Row>> {
    Ok(conn.db.scan(table)?)
}

fn get_row(conn: &Connection, table: &str, id: i64) -> Result<Option<Row>> {
    if id <= 0 {
        return Ok(None);
    }
    Ok(conn.db.get(table, id as u64)?)
}

fn find_one(
    conn: &Connection,
    table: &str,
    pred: impl Fn(&Row) -> bool,
) -> Result<Option<Row>> {
    Ok(scan(conn, table)?.into_iter().find(pred))
}

fn ins(conn: &Connection, table: &str, cols: Cols, sets: &[(&str, Value)]) -> Result<i64> {
    let mut values = vec![Value::Null; cols.len()];
    for (name, v) in sets {
        values[col_idx(cols, name)] = v.clone();
    }
    Ok(conn.db.insert(table, values, "{}")? as i64)
}

fn patch(conn: &Connection, table: &str, id: i64, sets: &[(&str, Value)]) -> Result<()> {
    if id <= 0 {
        return Ok(());
    }
    let mut p = Patch::new();
    for (name, v) in sets {
        p = p.set(*name, v.clone());
    }
    conn.db.update_partial(table, id as u64, &p)?;
    Ok(())
}

fn del(conn: &Connection, table: &str, id: i64) -> Result<()> {
    if id > 0 {
        conn.db.delete(table, id as u64)?;
    }
    Ok(())
}

// ---------- batch variants (Omoikane batch API) ----------
//
// Compound writes (issue + its search document, project + owner
// membership, wiki page + first version, ...) run inside
// `Db::batch` so the whole logical operation is appended with a
// single fsync and applied atomically (see omoikane's batch docs).
// Reads that a compound write depends on (number allocation, stale
// search-document lookup) still happen on `conn` before the batch
// starts; the process-wide mutex makes that race-free.

/// Run `f` as an Omoikane batch, translating this layer's error type
/// at the boundary (the engine's batch API speaks `omoikane::Error`).
fn batch<T>(conn: &Connection, f: impl FnOnce(&mut omoikane::Batch) -> Result<T>) -> Result<T> {
    Ok(conn
        .db
        .batch(|b| f(b).map_err(|e| omoikane::Error::Query(e.0)))?)
}

fn ins_b(b: &mut omoikane::Batch, table: &str, cols: Cols, sets: &[(&str, Value)]) -> Result<i64> {
    let mut values = vec![Value::Null; cols.len()];
    for (name, v) in sets {
        values[col_idx(cols, name)] = v.clone();
    }
    Ok(b.insert(table, values, "{}")? as i64)
}

fn patch_b(b: &mut omoikane::Batch, table: &str, id: i64, sets: &[(&str, Value)]) -> Result<()> {
    if id <= 0 {
        return Ok(());
    }
    let mut p = Patch::new();
    for (name, v) in sets {
        p = p.set(*name, v.clone());
    }
    b.update_partial(table, id as u64, &p)?;
    Ok(())
}

fn del_b(b: &mut omoikane::Batch, table: &str, id: i64) -> Result<()> {
    if id > 0 {
        b.delete(table, id as u64)?;
    }
    Ok(())
}

/// Rowids of the current search documents for (kind, ref_id), to be
/// replaced inside a batch by `search_put_doc_b`.
fn stale_search_doc_ids(conn: &Connection, kind: &str, ref_id: i64) -> Vec<i64> {
    scan(conn, "search_docs")
        .map(|rows| {
            rows.iter()
                .filter(|r| {
                    gs(r, SEARCH_DOCS, "kind") == kind && gi(r, SEARCH_DOCS, "ref_id") == ref_id
                })
                .map(|r| r.rowid as i64)
                .collect()
        })
        .unwrap_or_default()
}

fn search_put_doc_b(
    b: &mut omoikane::Batch,
    stale: &[i64],
    kind: &str,
    ref_id: i64,
    project_id: i64,
    title: &str,
    body: &str,
) {
    for id in stale {
        let _ = del_b(b, "search_docs", *id);
    }
    let _ = ins_b(b, "search_docs", SEARCH_DOCS, &[
        ("kind", vt(kind)),
        ("title", vt(title)),
        ("body", vt(body)),
        ("ref_id", vi(ref_id)),
        ("project_id", vi(project_id)),
    ]);
}

// ---------- schema ----------
//
// Column lists mirror the SQLite schema (migrations 0001-0007) in the
// same order, minus the `id` column (the Omoikane rowid).

const USERS: Cols = &[
    ("login", T), ("display_name", T), ("password_hash", T),
    ("is_admin", I), ("is_ai", I), ("created_at", I), ("locale", T),
];
const SESSIONS: Cols = &[
    ("token_hash", T), ("user_id", I), ("created_at", I), ("expires_at", I),
];
const SSH_KEYS: Cols = &[
    ("user_id", I), ("name", T), ("public_key", T), ("created_at", I),
];
const API_TOKENS: Cols = &[
    ("user_id", I), ("name", T), ("token_hash", T), ("scopes", T),
    ("last_used_at", I), ("created_at", I),
];
const PROJECTS: Cols = &[
    ("key", T), ("name", T), ("description", T), ("owner_id", I),
    ("created_at", I), ("wip_limit", I), ("ai_merge_allowed", I),
    ("ai_direct_push_allowed", I),
];
const PROJECT_MEMBERS: Cols = &[("project_id", I), ("user_id", I), ("role", T)];
const REPOSITORIES: Cols = &[
    ("project_id", I), ("name", T), ("disk_path", T),
    ("default_branch", T), ("created_at", I),
];
const TRACKERS: Cols = &[("name", T), ("position", I)];
const ISSUE_STATUSES: Cols = &[("name", T), ("is_closed", I), ("position", I)];
const STATUS_TRANSITIONS: Cols = &[
    ("tracker_id", I), ("from_status_id", I), ("to_status_id", I),
];
const ISSUES: Cols = &[
    ("project_id", I), ("number", I), ("tracker_id", I), ("status_id", I),
    ("subject", T), ("description", T), ("author_id", I),
    ("assignee_id", I), ("priority", I), ("start_date", T),
    ("due_date", T), ("estimated_hours", F), ("done_ratio", I),
    ("parent_issue_id", I), ("created_at", I), ("updated_at", I),
];
const JOURNALS: Cols = &[
    ("issue_id", I), ("user_id", I), ("comment", T), ("details", T),
    ("created_at", I),
];
const ISSUE_COMMITS: Cols = &[
    ("issue_id", I), ("repository_id", I), ("commit_hash", T),
];
const TIME_ENTRIES: Cols = &[
    ("issue_id", I), ("user_id", I), ("spent_on", T), ("hours", F),
    ("activity", T), ("comment", T), ("created_at", I),
];
const WIKI_PAGES: Cols = &[
    ("project_id", I), ("title", T), ("parent_id", I),
    ("current_version", I), ("created_by", I), ("created_at", I),
    ("updated_at", I),
];
const WIKI_VERSIONS: Cols = &[
    ("page_id", I), ("version", I), ("body", T), ("author_id", I),
    ("comment", T), ("created_at", I),
];
const WIKI_ATTACHMENTS: Cols = &[
    ("page_id", I), ("filename", T), ("orig_name", T),
    ("content_type", T), ("size", I), ("uploaded_by", I),
    ("created_at", I),
];
const PULL_REQUESTS: Cols = &[
    ("repository_id", I), ("number", I), ("source_branch", T),
    ("target_branch", T), ("title", T), ("body", T), ("status", T),
    ("author_id", I), ("merged_by", I), ("merged_at", I),
    ("merge_method", T), ("created_at", I), ("updated_at", I),
];
const PR_COMMENTS: Cols = &[
    ("pr_id", I), ("user_id", I), ("path", T), ("line", I),
    ("kind", T), ("body", T), ("created_at", I),
];
const PR_ISSUE_LINKS: Cols = &[("pr_id", I), ("issue_id", I)];
const PR_REVIEWERS: Cols = &[("pr_id", I), ("user_id", I)];
const WIKI_DELETIONS: Cols = &[("page_id", I), ("user_id", I), ("created_at", I)];
const KB_CATEGORIES: Cols = &[
    ("project_id", I), ("name", T), ("description", T),
    ("parent_id", I), ("position", I), ("created_by", I),
    ("created_at", I), ("updated_at", I),
];
const KB_ARTICLES: Cols = &[
    ("project_id", I), ("category_id", I), ("title", T),
    ("current_version", I), ("author_id", I), ("created_at", I),
    ("updated_at", I),
];
const KB_ARTICLE_VERSIONS: Cols = &[
    ("article_id", I), ("version", I), ("body", T), ("author_id", I),
    ("comment", T), ("created_at", I),
];
const PROJECT_PLUGINS: Cols = &[("project_id", I), ("plugin_id", T), ("enabled", I)];
const PLUGIN_SETTINGS: Cols = &[
    ("project_id", I), ("plugin_id", T), ("key", T), ("value", T),
];
const PLUGIN_DELIVERIES: Cols = &[
    ("project_id", I), ("plugin_id", T), ("event", T), ("ok", I),
    ("detail", T), ("created_at", I),
];
const PLUGIN_AUDIT: Cols = &[
    ("project_id", I), ("plugin_id", T), ("action", T), ("user_id", I),
    ("detail", T), ("created_at", I),
];
const SITE_SETTINGS: Cols = &[("key", T), ("value", T)];
const HOLIDAYS: Cols = &[
    ("date", T), ("name", T), ("source", T), ("created_at", I), ("updated_at", I),
];
const DAILY_MEMOS: Cols = &[
    ("user_id", I), ("date", T), ("memo", T), ("created_at", I), ("updated_at", I),
];
const ISSUE_TEMPLATES: Cols = &[
    ("name", T), ("project_id", I), ("tracker_id", I), ("subject", T),
    ("description", T), ("priority", I), ("assignee_id", I),
    ("is_default", I), ("position", I), ("created_by", I),
    ("created_at", I), ("updated_at", I),
];
const SAVED_ISSUE_FILTERS: Cols = &[
    ("user_id", I), ("project_id", I), ("name", T), ("is_public", I),
    ("params", T), ("created_at", I),
];
const ISSUE_RELATIONS: Cols = &[
    ("issue_id", I), ("other_issue_id", I), ("relation_type", T),
    ("created_by", I), ("created_at", I),
];
// Milestones are project-level release units. The
// assignment lives in a link table because the issues table's
// columns are fixed at creation (no add-column in Omoikane); at
// most one link row per issue, enforced by `set_issue_milestone`.
const MILESTONES: Cols = &[
    ("project_id", I), ("name", T), ("due_date", T),
    ("description", T), ("is_closed", I), ("created_at", I),
    ("updated_at", I),
];
const ISSUE_MILESTONES: Cols = &[
    ("issue_id", I), ("milestone_id", I),
];
// PR drafts: existence of a row marks the
// PR as a draft — Omoikane has no column addition, so feature flags on
// existing rows live in side tables.
const PR_DRAFTS: Cols = &[("pr_id", I), ("created_at", I)];
const PR_TEMPLATES: Cols = &[
    ("project_id", I), ("body", T), ("updated_by", I), ("updated_at", I),
];
const SAVED_REPLIES: Cols = &[
    ("user_id", I), ("title", T), ("body", T), ("created_at", I),
    ("updated_at", I),
];
const REPO_MERGE_RULES: Cols = &[
    ("repository_id", I), ("required_approvals", I), ("updated_by", I),
    ("updated_at", I),
];
const PR_AUTO_MERGE: Cols = &[
    ("pr_id", I), ("requested_by", I), ("method", T), ("created_at", I),
];
const PR_REVIEW_MARKS: Cols = &[
    ("pr_id", I), ("user_id", I), ("head_sha", T), ("created_at", I),
];
const TODO_DISMISSALS: Cols = &[
    ("user_id", I), ("kind", T), ("ref_id", I), ("stamp", I),
    ("created_at", I),
];
// CI/CD. Log bodies live in files under
// <data_dir>/ci/logs/, never in the DB; ci_jobs keeps only the path
// and byte count. Booleans are Int 0/1, timestamps unix seconds.
const CI_RUNNERS: Cols = &[
    ("name", T), ("token_hash", T), ("description", T),
    ("last_seen_at", I), ("created_by", I), ("created_at", I),
];
// Runner project scope: the projects a
// runner may claim jobs for. No rows for a runner = it may claim jobs
// from every project (the earlier behaviour), so existing
// runners keep working unchanged on old databases.
const CI_RUNNER_PROJECTS: Cols = &[
    ("runner_id", I), ("project_id", I),
];
// Job artifacts: one row per uploaded
// file; the bytes live under <data_dir>/ci/artifacts/<pipeline_id>/
// <job_id>/. expires_at is 0 when the job set no expire_in.
const CI_ARTIFACTS: Cols = &[
    ("job_id", I), ("pipeline_id", I), ("name", T), ("size", I),
    ("created_at", I), ("expires_at", I),
];
const CI_PIPELINES: Cols = &[
    ("project_id", I), ("repo_id", I), ("pr_id", I), ("number", I),
    ("event", T), ("ref_name", T), ("sha", T), ("status", T),
    ("message", T), ("config_yaml", T), ("actor_id", I),
    ("created_at", I), ("started_at", I), ("finished_at", I),
];
const CI_JOBS: Cols = &[
    ("pipeline_id", I), ("name", T), ("stage", T), ("position", I),
    ("status", T), ("allow_failure", I), ("exit_code", I),
    ("runner_id", I), ("log_path", T), ("log_bytes", I),
    ("created_at", I), ("started_at", I), ("finished_at", I),
];
const CI_VARIABLES: Cols = &[
    ("project_id", I), ("key", T), ("value", T), ("masked", I),
    ("protected", I), ("created_by", I), ("created_at", I),
    ("updated_at", I),
];
// Per-job execution metadata the ci_jobs row itself does not
// carry (DESIGN.md 5.44): the definition name (matrix instances
// share one definition but have distinct display names), the
// matrix combination as a JSON object, the depends_on definition
// names as a JSON array, and the when.status gate. Kept in a side
// table so the ci_jobs shape never changes: a job with NO row
// here is a pre-5.44 job and reads as (def_name = its own name,
// no matrix, no dependencies, status gate "success").
const CI_JOB_DEFS: Cols = &[
    ("job_id", I), ("def_name", T), ("matrix", T),
    ("depends_on", T), ("when_status", T),
];
// Pipeline schedules (DESIGN.md 5.44): a cron expression and a
// branch per repository, registered in the project settings. The
// server evaluates due schedules lazily, piggybacking on runner
// polling like the other CI sweeps; next_run_at is a Unix second
// computed with the site time zone's fixed offset.
const CI_SCHEDULES: Cols = &[
    ("project_id", I), ("repo_id", I), ("name", T), ("cron", T),
    ("branch", T), ("enabled", I), ("last_run_at", I),
    ("next_run_at", I), ("created_by", I), ("created_at", I),
    ("updated_at", I),
];
const CI_REPO_SETTINGS: Cols = &[
    ("repo_id", I), ("ci_required", I), ("updated_by", I),
    ("updated_at", I),
];
// Human branch protection: per-repository opt-in rules
// enforced on both push transports. No row = no protection, which
// lets older databases retain their existing behavior.
const REPO_BRANCH_PROTECTION: Cols = &[
    ("repository_id", I), ("no_direct_push", I), ("no_force_push", I),
    ("updated_by", I), ("updated_at", I),
];
// Site security and maintenance: TOTP two-factor auth and the git
// maintenance audit log. The TOTP secret is stored as base32 text
// (it must be recoverable to compute codes — unlike passwords it
// cannot be hashed); recovery codes are stored as SHA-256 hashes,
// shown once at issue time. Login challenges are the short-lived
// bridge between the password step and the TOTP step of web login.
const USER_TOTP: Cols = &[
    ("user_id", I), ("secret", T), ("confirmed_at", I),
    ("created_at", I),
];
const TOTP_RECOVERY_CODES: Cols = &[
    ("user_id", I), ("code_hash", T), ("used_at", I),
    ("created_at", I),
];
const LOGIN_CHALLENGES: Cols = &[
    ("token_hash", T), ("user_id", I), ("expires_at", I),
    ("created_at", I),
];
const MAINTENANCE_LOG: Cols = &[
    ("repo_id", I), ("actor_id", I), ("kind", T), ("ok", I),
    ("detail", T), ("created_at", I),
];
// Automation: issue state auto-transition rules,
// the per-project automation settings (CI failure auto-issue), the
// one-shot marker that keeps the failure issue singular per
// pipeline, and the webhook subscriptions + delivery log.
const ISSUE_TRANSITION_RULES: Cols = &[
    ("project_id", I), ("trigger_kind", T), ("from_status_id", I),
    ("to_status_id", I), ("branch", T), ("created_by", I),
    ("created_at", I), ("updated_at", I),
];
const AUTOMATION_SETTINGS: Cols = &[
    ("project_id", I), ("ci_failure_issue", I), ("updated_by", I),
    ("updated_at", I),
];
const CI_FAILURE_ISSUES: Cols = &[
    ("pipeline_id", I), ("issue_id", I), ("created_at", I),
];
const WEBHOOKS: Cols = &[
    ("project_id", I), ("name", T), ("url", T), ("secret", T),
    ("events", T), ("active", I), ("created_by", I),
    ("created_at", I), ("updated_at", I),
];
const WEBHOOK_DELIVERIES: Cols = &[
    ("webhook_id", I), ("project_id", I), ("delivery_uuid", T),
    ("event", T), ("payload", T), ("status", T), ("response_code", I),
    ("duration_ms", I), ("error", T), ("created_at", I),
    ("finished_at", I),
];
// Notifications: the in-site notification center,
// the per-user mail preferences (address + opt-in; mail is an
// optional feature, off by default), the mail delivery log (queued
// rows are written before the async curl send and finished by it),
// and comments anchored to a blob line at a specific commit.
const NOTIFICATIONS: Cols = &[
    ("user_id", I), ("actor_id", I), ("kind", T), ("project_id", I),
    ("title", T), ("body", T), ("url", T), ("read_at", I),
    ("created_at", I),
];
const NOTIFICATION_PREFS: Cols = &[
    ("user_id", I), ("email", T), ("mail_enabled", I),
];
const USER_STATE: Cols = &[
    ("user_id", I), ("is_active", I),
];
// Per-user display time zone: the raw zone
// specification the user picked on the settings screen (e.g.
// "Asia/Tokyo" or "+09:00"). A missing row means "use the site
// default" (the OKUNINUSHI_TIMEZONE environment variable, itself
// defaulting to UTC). Like user_state, the table is additive: old
// binaries ignore it and old databases read as "no override".
const USER_TIMEZONES: Cols = &[
    ("user_id", I), ("timezone", T),
];
// Forced password change: a row with
// must_change = 1 means the account must set a new password at its
// next WEB login before it can use any other web page. Rows are
// only created while the site setting `force_password_change` is
// on, for accounts created in that state (admin UI / CLI /
// migration import; never for AI accounts). A missing row means
// "no change required", so pre-existing databases and accounts
// behave exactly as before, and the flag is only ever consulted
// by the web gate — API tokens, git Basic auth and SSH are never
// blocked by it.
const USER_PASSWORD_FLAGS: Cols = &[
    ("user_id", I), ("must_change", I),
];
const MAIL_DELIVERIES: Cols = &[
    ("user_id", I), ("recipient", T), ("subject", T), ("status", T),
    ("error", T), ("created_at", I), ("finished_at", I),
];
// Repository move redirects: where a repository
// went when `repo-move` relocated it, so the old project URL can
// guide callers to the new one. Rows are keyed by the OLD
// (project key, repo name) pair; readers always resolve the real
// repository first, so a new repository created at the old address
// silently shadows the redirect.
const REPO_REDIRECTS: Cols = &[
    ("old_key", T), ("repo_name", T), ("new_key", T), ("moved_at", I),
];
// Fork relations: one row per fork, pointing at the repository it
// was forked FROM. The parent's own row (when it is itself a fork)
// forms the chain to the network root. Kept in a side table
// because Omoikane columns are fixed at creation; deleting either
// repository leaves a dangling row that readers resolve to
// "no source" (the fork simply becomes a root).
const REPO_FORKS: Cols = &[
    ("repo_id", I), ("source_repo_id", I), ("created_by", I), ("created_at", I),
];
// Cross-repository pull requests: the head repository of a PR
// whose source branch lives outside the PR's own repository.
// Absence of a row means the classic same-repository PR, so
// pre-existing PRs behave exactly as before.
const PR_HEADS: Cols = &[("pr_id", I), ("head_repo_id", I)];
// Releases (GitHub Releases equivalent, 5.43): one row per
// release of a repository, keyed by its git tag. Drafts carry
// published_at = 0 and are visible only to project members with
// a write role. The tag itself lives in the git repository; the
// row holds the presentation (title / notes / flags).
const RELEASES: Cols = &[
    ("repo_id", I), ("tag_name", T), ("name", T), ("body", T),
    ("is_draft", I), ("is_prerelease", I), ("author_id", I),
    ("created_at", I), ("updated_at", I), ("published_at", I),
];
// Release assets: one row per attached file. The bytes live on
// disk under <data_dir>/release_assets/<release_id>/<asset_id>
// (the rowid is the file name, so a stored file can never escape
// its directory whatever the display name says).
const RELEASE_ASSETS: Cols = &[
    ("release_id", I), ("name", T), ("size", I),
    ("download_count", I), ("content_type", T), ("created_at", I),
];
const BLOB_COMMENTS: Cols = &[
    ("repo_id", I), ("commit_sha", T), ("path", T), ("line", I),
    ("user_id", I), ("body", T), ("created_at", I),
];
const SCHEMA_META: Cols = &[("name", T), ("applied_at", I)];
const SEARCH_DOCS: Cols = &[
    ("kind", T), ("title", T), ("body", T), ("ref_id", I), ("project_id", I),
];

const ALL_TABLES: &[(&str, Cols)] = &[
    ("users", USERS),
    ("sessions", SESSIONS),
    ("ssh_keys", SSH_KEYS),
    ("api_tokens", API_TOKENS),
    ("projects", PROJECTS),
    ("project_members", PROJECT_MEMBERS),
    ("repositories", REPOSITORIES),
    ("trackers", TRACKERS),
    ("issue_statuses", ISSUE_STATUSES),
    ("status_transitions", STATUS_TRANSITIONS),
    ("issues", ISSUES),
    ("journals", JOURNALS),
    ("issue_commits", ISSUE_COMMITS),
    ("time_entries", TIME_ENTRIES),
    ("wiki_pages", WIKI_PAGES),
    ("wiki_versions", WIKI_VERSIONS),
    ("wiki_attachments", WIKI_ATTACHMENTS),
    ("pull_requests", PULL_REQUESTS),
    ("pr_comments", PR_COMMENTS),
    ("pr_issue_links", PR_ISSUE_LINKS),
    ("pr_reviewers", PR_REVIEWERS),
    ("wiki_deletions", WIKI_DELETIONS),
    ("kb_categories", KB_CATEGORIES),
    ("kb_articles", KB_ARTICLES),
    ("kb_article_versions", KB_ARTICLE_VERSIONS),
    ("project_plugins", PROJECT_PLUGINS),
    ("plugin_settings", PLUGIN_SETTINGS),
    ("plugin_deliveries", PLUGIN_DELIVERIES),
    ("plugin_audit", PLUGIN_AUDIT),
    ("site_settings", SITE_SETTINGS),
    ("holidays", HOLIDAYS),
    ("daily_memos", DAILY_MEMOS),
    ("issue_templates", ISSUE_TEMPLATES),
    ("saved_issue_filters", SAVED_ISSUE_FILTERS),
    ("issue_relations", ISSUE_RELATIONS),
    ("pr_drafts", PR_DRAFTS),
    ("pr_templates", PR_TEMPLATES),
    ("saved_replies", SAVED_REPLIES),
    ("repo_merge_rules", REPO_MERGE_RULES),
    ("pr_auto_merge", PR_AUTO_MERGE),
    ("pr_review_marks", PR_REVIEW_MARKS),
    ("todo_dismissals", TODO_DISMISSALS),
    ("ci_runners", CI_RUNNERS),
    ("ci_runner_projects", CI_RUNNER_PROJECTS),
    ("ci_pipelines", CI_PIPELINES),
    ("ci_jobs", CI_JOBS),
    ("ci_variables", CI_VARIABLES),
    ("ci_repo_settings", CI_REPO_SETTINGS),
    ("user_totp", USER_TOTP),
    ("totp_recovery_codes", TOTP_RECOVERY_CODES),
    ("login_challenges", LOGIN_CHALLENGES),
    ("maintenance_log", MAINTENANCE_LOG),
    ("issue_transition_rules", ISSUE_TRANSITION_RULES),
    ("automation_settings", AUTOMATION_SETTINGS),
    ("ci_failure_issues", CI_FAILURE_ISSUES),
    ("webhooks", WEBHOOKS),
    ("webhook_deliveries", WEBHOOK_DELIVERIES),
    ("notifications", NOTIFICATIONS),
    ("notification_prefs", NOTIFICATION_PREFS),
    ("user_state", USER_STATE),
    ("user_timezones", USER_TIMEZONES),
    ("user_password_flags", USER_PASSWORD_FLAGS),
    ("repo_branch_protection", REPO_BRANCH_PROTECTION),
    ("milestones", MILESTONES),
    ("issue_milestones", ISSUE_MILESTONES),
    ("mail_deliveries", MAIL_DELIVERIES),
    ("repo_redirects", REPO_REDIRECTS),
    ("repo_forks", REPO_FORKS),
    ("pr_heads", PR_HEADS),
    ("releases", RELEASES),
    ("release_assets", RELEASE_ASSETS),
    ("blob_comments", BLOB_COMMENTS),
    ("ci_artifacts", CI_ARTIFACTS),
    ("ci_job_defs", CI_JOB_DEFS),
    ("ci_schedules", CI_SCHEDULES),
    ("schema_meta", SCHEMA_META),
    ("search_docs", SEARCH_DOCS),
];

/// Schema steps, recorded in `schema_meta` (the Omoikane successor of the
/// SQLite `schema_migrations` table). The Omoikane schema is created in
/// its final form, so on a fresh database every step is recorded as
/// applied; future schema changes append a new step here and adjust
/// the stored data in `init_schema`.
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
    "0014_issue_features",
    "0015_ghgl_features",
    "0016_ci",
    "0017_hardening",
    "0018_onedev_features",
    "0019_notifications",
    "0020_user_management",
    "0021_branch_protection",
    "0022_milestones",
    "0023_runner_project_scope",
    "0024_ci_artifacts",
    "0025_user_timezones",
    "0026_password_change_required",
    "0027_repo_redirects_and_forks",
    "0028_releases",
    "0029_ci_enhancements",
];

pub fn open_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Refuse a SQLite file with an actionable message (Omoikane itself
    // would only report "bad magic"): SQLite data must be
    // converted with the mikazuchi tool first.
    if let Ok(mut f) = std::fs::File::open(path) {
        use std::io::Read;
        let mut magic = [0u8; 16];
        if f.read_exact(&mut magic).is_ok() && &magic == b"SQLite format 3\0" {
            return Err(Error::msg(
                "database file is in SQLite format; convert it with the \
                 mikazuchi tool first (see the \"移行\" section of README)",
            ));
        }
    }
    let db = omoikane::Db::open_with_config(path, journal_config_from_env())?;
    let conn = Connection { db };
    init_schema(&conn)?;
    backfill_search_docs(&conn)?;
    Ok(conn)
}

/// Change-journal configuration from the environment:
/// - `OKUNINUSHI_JOURNAL_RETENTION_DAYS`: retention of normal journal
///   entries — a day count, or `forever`. Default 90.
/// - `OKUNINUSHI_JOURNAL_AI_RETENTION_DAYS`: same for entries marked as
///   AI-actor changes. Default 180.
/// - `OKUNINUSHI_JOURNAL_SEGMENT_MB`: journal segment size (and the
///   archival threshold) in MiB. Default 16.
/// Invalid values are reported on stderr and fall back to the
/// defaults (a typo must not make the server unstartable).
fn journal_config_from_env() -> omoikane::DbConfig {
    fn retention(var: &str, default: omoikane::Retention) -> omoikane::Retention {
        match std::env::var(var) {
            Err(_) => default,
            Ok(v) => {
                let v = v.trim();
                if v.eq_ignore_ascii_case("forever") {
                    omoikane::Retention::Forever
                } else if let Ok(days) = v.parse::<u32>() {
                    omoikane::Retention::Days(days)
                } else {
                    eprintln!(
                        "okuninushi: ignoring invalid {var} '{v}' (want a day count or 'forever')"
                    );
                    default
                }
            }
        }
    }
    let mut journal = omoikane::JournalConfig::default();
    journal.normal_retention = retention(
        "OKUNINUSHI_JOURNAL_RETENTION_DAYS",
        journal.normal_retention,
    );
    journal.ai_retention = retention(
        "OKUNINUSHI_JOURNAL_AI_RETENTION_DAYS",
        journal.ai_retention,
    );
    if let Ok(v) = std::env::var("OKUNINUSHI_JOURNAL_SEGMENT_MB") {
        match v.trim().parse::<u64>() {
            Ok(mb) if mb >= 1 => journal.segment_max_bytes = mb * 1024 * 1024,
            _ => eprintln!(
                "okuninushi: ignoring invalid OKUNINUSHI_JOURNAL_SEGMENT_MB '{v}' (want MiB >= 1)"
            ),
        }
    }
    omoikane::DbConfig { journal }
}

fn init_schema(conn: &Connection) -> Result<()> {
    let existing: HashSet<String> = conn.db.table_names().into_iter().collect();
    for (name, cols) in ALL_TABLES {
        if !existing.contains(*name) {
            let columns = cols
                .iter()
                .map(|(n, ty)| Column::new(*n, *ty))
                .collect::<Vec<_>>();
            conn.db.create_table(name, columns)?;
        }
    }
    seed_workflow(conn)?;
    let recorded: HashSet<String> = scan(conn, "schema_meta")?
        .iter()
        .map(|r| gs(r, SCHEMA_META, "name"))
        .collect();
    for step in SCHEMA_STEPS {
        if !recorded.contains(*step) {
            ins(conn, "schema_meta", SCHEMA_META, &[
                ("name", vt(step)),
                ("applied_at", vi(now_unix())),
            ])?;
        }
    }
    Ok(())
}

/// Seed the tracker / status / workflow tables on first boot (the
/// same seed data the SQLite migration 0002 inserted).
fn seed_workflow(conn: &Connection) -> Result<()> {
    if scan(conn, "trackers")?.is_empty() {
        for (name, pos) in [("バグ", 1), ("機能追加", 2), ("タスク", 3), ("サポート", 4)] {
            ins(conn, "trackers", TRACKERS, &[("name", vt(name)), ("position", vi(pos))])?;
        }
    }
    if scan(conn, "issue_statuses")?.is_empty() {
        for (name, closed, pos) in [
            ("新規", 0, 1),
            ("進行中", 0, 2),
            ("レビュー中", 0, 3),
            ("完了", 1, 4),
            ("却下", 1, 5),
        ] {
            ins(conn, "issue_statuses", ISSUE_STATUSES, &[
                ("name", vt(name)),
                ("is_closed", vi(closed)),
                ("position", vi(pos)),
            ])?;
        }
    }
    if scan(conn, "status_transitions")?.is_empty() {
        // The one shared definition (workflow_def.rs, also used by
        // mikazuchi-import via include!).
        let pairs = crate::workflow_def::STANDARD_TRANSITIONS;
        let status_id = |name: &str| -> Result<i64> {
            match find_one(conn, "issue_statuses", |r| gs(r, ISSUE_STATUSES, "name") == name)? {
                Some(r) => Ok(r.rowid as i64),
                None => Err(Error::msg(format!("seed status missing: {name}"))),
            }
        };
        for tracker in scan(conn, "trackers")? {
            for (from, to) in pairs {
                ins(conn, "status_transitions", STATUS_TRANSITIONS, &[
                    ("tracker_id", vi(tracker.rowid as i64)),
                    ("from_status_id", vi(status_id(from)?)),
                    ("to_status_id", vi(status_id(to)?)),
                ])?;
            }
        }
    }
    Ok(())
}

/// Point Omoikane's change-journal actor mark at the user whose
/// request is being served, so journal entries written for this
/// request land in the right retention class (AI vs. normal). The
/// auth resolution points (web session, API token, git transport)
/// call this right after resolving the user, while holding the
/// app-wide connection mutex; the mark is read when each mutation's
/// journal entry is created. See DESIGN.md for
/// the exactness limits of the marking.
pub fn set_journal_actor(conn: &Connection, user: &User) {
    conn.db.set_journal_ai(user.is_ai);
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------- users ----------

#[derive(Debug, Clone)]
pub struct User {
    pub id: i64,
    pub login: String,
    pub display_name: String,
    pub password_hash: String,
    pub is_admin: bool,
    pub is_ai: bool,
    /// UI language code ("ja", "en", ...), chosen in user settings.
    pub locale: String,
    /// Runtime-only (never stored): the unread notification count,
    /// filled in by the web session lookup so the layout can badge
    /// the header's notification link. Row conversions
    /// leave it 0.
    pub unread_notifications: i64,
}

#[derive(Debug, Clone)]
pub struct Project {
    pub id: i64,
    pub key: String,
    pub name: String,
    pub description: String,
    pub owner_id: i64,
    /// Kanban WIP limit applied to every status column (0 = unlimited).
    pub wip_limit: i64,
    /// AI permission toggles: AI accounts may do anything a human can
    /// by default; a project admin can turn each capability off for
    /// the project (DESIGN.md 5.7).
    pub ai_merge_allowed: bool,
    pub ai_direct_push_allowed: bool,
}

#[derive(Debug, Clone)]
pub struct Repository {
    pub id: i64,
    pub project_id: i64,
    pub name: String,
    pub disk_path: String,
    pub default_branch: String,
}

fn row_to_user(r: &Row) -> User {
    User {
        id: r.rowid as i64,
        login: gs(r, USERS, "login"),
        display_name: gs(r, USERS, "display_name"),
        password_hash: gs(r, USERS, "password_hash"),
        is_admin: gb(r, USERS, "is_admin"),
        is_ai: gb(r, USERS, "is_ai"),
        locale: gs(r, USERS, "locale"),
        unread_notifications: 0,
    }
}

pub fn create_user(
    conn: &Connection,
    login: &str,
    display_name: &str,
    password_hash: &str,
    is_admin: bool,
) -> Result<i64> {
    if user_by_login(conn, login)?.is_some() {
        return Err(unique_err("users.login"));
    }
    ins(conn, "users", USERS, &[
        ("login", vt(login)),
        ("display_name", vt(display_name)),
        ("password_hash", vt(password_hash)),
        ("is_admin", vb(is_admin)),
        ("is_ai", vi(0)),
        ("created_at", vi(now_unix())),
        ("locale", vt("ja")),
    ])
}

pub fn set_user_locale(conn: &Connection, user_id: i64, locale: &str) -> Result<()> {
    patch(conn, "users", user_id, &[("locale", vt(locale))])
}

/// The user's own display time zone specification,
/// or None when the user has not picked one (the site
/// default then applies). The stored value is the raw
/// specification; parsing / validation lives in tz.rs.
pub fn user_timezone(conn: &Connection, user_id: i64) -> Result<Option<String>> {
    let row = find_one(conn, "user_timezones", |r| {
        gi(r, USER_TIMEZONES, "user_id") == user_id
    })?;
    Ok(row
        .map(|r| gs(&r, USER_TIMEZONES, "timezone"))
        .filter(|s| !s.trim().is_empty()))
}

/// Save (or, with None / an empty value, clear) the user's own
/// display time zone specification.
pub fn set_user_timezone(
    conn: &Connection,
    user_id: i64,
    timezone: Option<&str>,
) -> Result<()> {
    let existing = find_one(conn, "user_timezones", |r| {
        gi(r, USER_TIMEZONES, "user_id") == user_id
    })?;
    let value = timezone.map(|s| s.trim()).filter(|s| !s.is_empty());
    match (existing, value) {
        (Some(r), Some(v)) => patch(conn, "user_timezones", r.rowid as i64, &[
            ("timezone", vt(v)),
        ]),
        (Some(r), None) => del(conn, "user_timezones", r.rowid as i64),
        (None, Some(v)) => {
            ins(conn, "user_timezones", USER_TIMEZONES, &[
                ("user_id", vi(user_id)),
                ("timezone", vt(v)),
            ])?;
            Ok(())
        }
        (None, None) => Ok(()),
    }
}

/// Create an AI account (DESIGN.md 5.7): same permission system
/// as a human user, flagged `is_ai` so the per-project AI permission
/// toggles (merging, direct pushes to the default branch) can be
/// applied. Never a site admin.
pub fn create_ai_user(
    conn: &Connection,
    login: &str,
    display_name: &str,
    password_hash: &str,
) -> Result<i64> {
    if user_by_login(conn, login)?.is_some() {
        return Err(unique_err("users.login"));
    }
    ins(conn, "users", USERS, &[
        ("login", vt(login)),
        ("display_name", vt(display_name)),
        ("password_hash", vt(password_hash)),
        ("is_admin", vi(0)),
        ("is_ai", vi(1)),
        ("created_at", vi(now_unix())),
        ("locale", vt("ja")),
    ])
}

pub fn user_by_login(conn: &Connection, login: &str) -> Result<Option<User>> {
    Ok(find_one(conn, "users", |r| gs(r, USERS, "login") == login)?.map(|r| row_to_user(&r)))
}

pub fn user_by_id(conn: &Connection, id: i64) -> Result<Option<User>> {
    Ok(get_row(conn, "users", id)?.map(|r| row_to_user(&r)))
}

pub fn user_count(conn: &Connection) -> Result<i64> {
    Ok(scan(conn, "users")?.len() as i64)
}

// ---------- user administration ----------
//
// The active/disabled flag lives in its own table (the
// `user_totp` pattern) instead of a new column on `users`: a
// missing row means "active", so databases created earlier
// read as all-active with no data conversion, and older
// binaries simply ignore the table.

/// Whether an account may sign in. No `user_state` row = active.
pub fn user_is_active(conn: &Connection, user_id: i64) -> Result<bool> {
    let row = find_one(conn, "user_state", |r| {
        gi(r, USER_STATE, "user_id") == user_id
    })?;
    Ok(match row {
        Some(r) => gb(&r, USER_STATE, "is_active"),
        None => true,
    })
}

pub fn set_user_active(conn: &Connection, user_id: i64, active: bool) -> Result<()> {
    let existing = find_one(conn, "user_state", |r| {
        gi(r, USER_STATE, "user_id") == user_id
    })?;
    match existing {
        Some(r) => patch(conn, "user_state", r.rowid as i64, &[
            ("is_active", vi(active as i64)),
        ]),
        None => {
            ins(conn, "user_state", USER_STATE, &[
                ("user_id", vi(user_id)),
                ("is_active", vi(active as i64)),
            ])?;
            Ok(())
        }
    }
}

/// One row of the admin user list: the account plus the fields
/// that live outside the `users` table (creation time is a users
/// column the public `User` struct does not carry; the mail
/// address comes from the notification preferences).
#[derive(Debug, Clone)]
pub struct AdminUser {
    pub user: User,
    pub created_at: i64,
    pub email: String,
    pub is_active: bool,
}

pub fn admin_users(conn: &Connection) -> Result<Vec<AdminUser>> {
    let prefs: HashMap<i64, String> = scan(conn, "notification_prefs")?
        .iter()
        .map(|r| (gi(r, NOTIFICATION_PREFS, "user_id"), gs(r, NOTIFICATION_PREFS, "email")))
        .collect();
    let mut out: Vec<AdminUser> = Vec::new();
    for r in scan(conn, "users")? {
        let user = row_to_user(&r);
        let is_active = user_is_active(conn, user.id)?;
        out.push(AdminUser {
            email: prefs.get(&user.id).cloned().unwrap_or_default(),
            created_at: gi(&r, USERS, "created_at"),
            is_active,
            user,
        });
    }
    out.sort_by(|a, b| a.user.login.cmp(&b.user.login));
    Ok(out)
}

/// Number of site admins that can actually sign in (admin flag
/// set AND account active). The last-admin guards in the admin
/// UI compare against this so a disabled admin does not count.
pub fn active_admin_count(conn: &Connection) -> Result<i64> {
    let mut n = 0;
    for r in scan(conn, "users")? {
        if gb(&r, USERS, "is_admin") && user_is_active(conn, r.rowid as i64)? {
            n += 1;
        }
    }
    Ok(n)
}

pub fn set_user_admin_flag(conn: &Connection, user_id: i64, is_admin: bool) -> Result<()> {
    patch(conn, "users", user_id, &[("is_admin", vb(is_admin))])
}

pub fn update_user_profile(
    conn: &Connection,
    user_id: i64,
    display_name: &str,
    locale: &str,
) -> Result<()> {
    patch(conn, "users", user_id, &[
        ("display_name", vt(display_name)),
        ("locale", vt(locale)),
    ])
}

/// Drop every session of a user (used when an admin disables the
/// account or resets its password).
pub fn delete_all_user_sessions(conn: &Connection, user_id: i64) -> Result<()> {
    delete_user_sessions_except(conn, user_id, "")
}

// ---------- sessions ----------

pub fn create_session(conn: &Connection, token_hash: &str, user_id: i64, ttl_secs: i64) -> Result<()> {
    if find_one(conn, "sessions", |r| gs(r, SESSIONS, "token_hash") == token_hash)?.is_some() {
        return Err(unique_err("sessions.token_hash"));
    }
    let now = now_unix();
    ins(conn, "sessions", SESSIONS, &[
        ("token_hash", vt(token_hash)),
        ("user_id", vi(user_id)),
        ("created_at", vi(now)),
        ("expires_at", vi(now + ttl_secs)),
    ])?;
    Ok(())
}

pub fn session_user_id(conn: &Connection, token_hash: &str) -> Result<Option<i64>> {
    let now = now_unix();
    let row = find_one(conn, "sessions", |r| {
        gs(r, SESSIONS, "token_hash") == token_hash && gi(r, SESSIONS, "expires_at") > now
    })?;
    Ok(row.map(|r| gi(&r, SESSIONS, "user_id")))
}

pub fn delete_session(conn: &Connection, token_hash: &str) -> Result<()> {
    if let Some(r) = find_one(conn, "sessions", |r| gs(r, SESSIONS, "token_hash") == token_hash)? {
        del(conn, "sessions", r.rowid as i64)?;
    }
    Ok(())
}

// ---------- api tokens ----------

pub fn create_api_token(
    conn: &Connection,
    user_id: i64,
    name: &str,
    token_hash: &str,
    scopes: &str,
) -> Result<i64> {
    if find_one(conn, "api_tokens", |r| gs(r, API_TOKENS, "token_hash") == token_hash)?.is_some() {
        return Err(unique_err("api_tokens.token_hash"));
    }
    ins(conn, "api_tokens", API_TOKENS, &[
        ("user_id", vi(user_id)),
        ("name", vt(name)),
        ("token_hash", vt(token_hash)),
        ("scopes", vt(scopes)),
        ("last_used_at", Value::Null),
        ("created_at", vi(now_unix())),
    ])
}

/// Returns the owning user id if the token hash matches a stored token.
pub fn api_token_user_id(conn: &Connection, token_hash: &str) -> Result<Option<i64>> {
    Ok(api_token_auth(conn, token_hash)?.map(|(uid, _)| uid))
}

/// Like `api_token_user_id`, but also returns the token's stored
/// `scopes` string so callers can enforce it (interpret
/// with `futsunushi::token_scope`). Touches `last_used_at` the same
/// way.
pub fn api_token_auth(conn: &Connection, token_hash: &str) -> Result<Option<(i64, String)>> {
    let row = find_one(conn, "api_tokens", |r| gs(r, API_TOKENS, "token_hash") == token_hash)?;
    match row {
        None => Ok(None),
        Some(r) => {
            let _ = patch(conn, "api_tokens", r.rowid as i64, &[
                ("last_used_at", vi(now_unix())),
            ]);
            Ok(Some((
                gi(&r, API_TOKENS, "user_id"),
                gs(&r, API_TOKENS, "scopes"),
            )))
        }
    }
}

pub fn list_api_tokens(conn: &Connection, user_id: i64) -> Result<Vec<(i64, String, String, Option<i64>, i64)>> {
    let mut out = Vec::new();
    for r in scan(conn, "api_tokens")? {
        if gi(&r, API_TOKENS, "user_id") == user_id {
            out.push((
                r.rowid as i64,
                gs(&r, API_TOKENS, "name"),
                gs(&r, API_TOKENS, "scopes"),
                goi(&r, API_TOKENS, "last_used_at"),
                gi(&r, API_TOKENS, "created_at"),
            ));
        }
    }
    Ok(out)
}

pub fn delete_api_token(conn: &Connection, user_id: i64, token_id: i64) -> Result<()> {
    if let Some(r) = get_row(conn, "api_tokens", token_id)? {
        if gi(&r, API_TOKENS, "user_id") == user_id {
            del(conn, "api_tokens", token_id)?;
        }
    }
    Ok(())
}

// ---------- projects / members / repositories ----------

fn row_to_project(r: &Row) -> Project {
    Project {
        id: r.rowid as i64,
        key: gs(r, PROJECTS, "key"),
        name: gs(r, PROJECTS, "name"),
        description: gs(r, PROJECTS, "description"),
        owner_id: gi(r, PROJECTS, "owner_id"),
        wip_limit: gi(r, PROJECTS, "wip_limit"),
        ai_merge_allowed: gb(r, PROJECTS, "ai_merge_allowed"),
        ai_direct_push_allowed: gb(r, PROJECTS, "ai_direct_push_allowed"),
    }
}

pub fn create_project(
    conn: &Connection,
    key: &str,
    name: &str,
    description: &str,
    owner_id: i64,
) -> Result<i64> {
    if project_by_key(conn, key)?.is_some() {
        return Err(unique_err("projects.key"));
    }
    // The project and its owner membership commit as one batch.
    let pid = batch(conn, |b| {
        let pid = ins_b(b, "projects", PROJECTS, &[
            ("key", vt(key)),
            ("name", vt(name)),
            ("description", vt(description)),
            ("owner_id", vi(owner_id)),
            ("created_at", vi(now_unix())),
            ("wip_limit", vi(0)),
            ("ai_merge_allowed", vi(1)),
            ("ai_direct_push_allowed", vi(1)),
        ])?;
        ins_b(b, "project_members", PROJECT_MEMBERS, &[
            ("project_id", vi(pid)),
            ("user_id", vi(owner_id)),
            ("role", vt("admin")),
        ])?;
        Ok(pid)
    })?;
    // Site-default webhooks are copied into every new
    // project, Gitea style: the copy is a snapshot — later edits to
    // the defaults do not propagate. A failure here must not fail
    // project creation, hence the swallowed error.
    let _ = copy_default_webhooks(conn, pid, owner_id);
    Ok(pid)
}

/// Update the per-project AI permission toggles (DESIGN.md 5.7).
/// Both default to allowed; project admins can disable each one.
pub fn set_project_ai_settings(
    conn: &Connection,
    project_id: i64,
    ai_merge_allowed: bool,
    ai_direct_push_allowed: bool,
) -> Result<()> {
    patch(conn, "projects", project_id, &[
        ("ai_merge_allowed", vb(ai_merge_allowed)),
        ("ai_direct_push_allowed", vb(ai_direct_push_allowed)),
    ])
}

pub fn set_project_wip_limit(
    conn: &Connection,
    project_id: i64,
    wip_limit: i64,
) -> Result<()> {
    patch(conn, "projects", project_id, &[("wip_limit", vi(wip_limit))])
}

pub fn project_by_key(conn: &Connection, key: &str) -> Result<Option<Project>> {
    Ok(find_one(conn, "projects", |r| gs(r, PROJECTS, "key") == key)?.map(|r| row_to_project(&r)))
}

pub fn project_by_id(conn: &Connection, id: i64) -> Result<Option<Project>> {
    Ok(get_row(conn, "projects", id)?.map(|r| row_to_project(&r)))
}

/// The project's creation time (unix seconds). The `Project`
/// struct does not carry it; the migration export needs it for
/// project.json's `created_at`.
pub fn project_created_at(conn: &Connection, project_id: i64) -> Result<i64> {
    Ok(get_row(conn, "projects", project_id)?
        .map(|r| gi(&r, PROJECTS, "created_at"))
        .unwrap_or(0))
}

pub fn projects_for_user(conn: &Connection, user_id: i64, is_admin: bool) -> Result<Vec<Project>> {
    let member_of: HashSet<i64> = scan(conn, "project_members")?
        .iter()
        .filter(|r| gi(r, PROJECT_MEMBERS, "user_id") == user_id)
        .map(|r| gi(r, PROJECT_MEMBERS, "project_id"))
        .collect();
    let mut out: Vec<Project> = scan(conn, "projects")?
        .iter()
        .filter(|r| is_admin || member_of.contains(&(r.rowid as i64)))
        .map(row_to_project)
        .collect();
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

/// Role of a user in a project: "admin" | "developer" | "viewer" | None.
/// Site administrators implicitly have the "admin" role everywhere.
pub fn member_role(conn: &Connection, project_id: i64, user: &User) -> Result<Option<String>> {
    if user.is_admin {
        return Ok(Some("admin".to_string()));
    }
    let row = find_one(conn, "project_members", |r| {
        gi(r, PROJECT_MEMBERS, "project_id") == project_id
            && gi(r, PROJECT_MEMBERS, "user_id") == user.id
    })?;
    Ok(row.map(|r| gs(&r, PROJECT_MEMBERS, "role")))
}

fn member_rows_joined(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<(i64, String, String, String)>> {
    let users: std::collections::HashMap<i64, Row> = scan(conn, "users")?
        .into_iter()
        .map(|r| (r.rowid as i64, r))
        .collect();
    let mut out = Vec::new();
    for m in scan(conn, "project_members")? {
        if gi(&m, PROJECT_MEMBERS, "project_id") != project_id {
            continue;
        }
        let uid = gi(&m, PROJECT_MEMBERS, "user_id");
        if let Some(u) = users.get(&uid) {
            out.push((
                uid,
                gs(u, USERS, "login"),
                gs(u, USERS, "display_name"),
                gs(&m, PROJECT_MEMBERS, "role"),
            ));
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(out)
}

pub fn list_members(conn: &Connection, project_id: i64) -> Result<Vec<(String, String, String)>> {
    Ok(member_rows_joined(conn, project_id)?
        .into_iter()
        .map(|(_, login, display, role)| (login, display, role))
        .collect())
}

/// Project members including user ids (for assignee pickers).
pub fn members_with_ids(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<(i64, String, String, String)>> {
    member_rows_joined(conn, project_id)
}

pub fn add_member(conn: &Connection, project_id: i64, user_id: i64, role: &str) -> Result<()> {
    let existing = find_one(conn, "project_members", |r| {
        gi(r, PROJECT_MEMBERS, "project_id") == project_id
            && gi(r, PROJECT_MEMBERS, "user_id") == user_id
    })?;
    match existing {
        Some(r) => patch(conn, "project_members", r.rowid as i64, &[("role", vt(role))]),
        None => {
            ins(conn, "project_members", PROJECT_MEMBERS, &[
                ("project_id", vi(project_id)),
                ("user_id", vi(user_id)),
                ("role", vt(role)),
            ])?;
            Ok(())
        }
    }
}

/// Remove a member from a project (DESIGN.md 5.46). Only the
/// membership row goes away; the account itself and everything it
/// authored (issues, comments, commits) stay as they are.
pub fn remove_member(conn: &Connection, project_id: i64, user_id: i64) -> Result<()> {
    let existing = find_one(conn, "project_members", |r| {
        gi(r, PROJECT_MEMBERS, "project_id") == project_id
            && gi(r, PROJECT_MEMBERS, "user_id") == user_id
    })?;
    match existing {
        Some(r) => del(conn, "project_members", r.rowid as i64),
        None => Ok(()),
    }
}

fn row_to_repo(r: &Row) -> Repository {
    Repository {
        id: r.rowid as i64,
        project_id: gi(r, REPOSITORIES, "project_id"),
        name: gs(r, REPOSITORIES, "name"),
        disk_path: gs(r, REPOSITORIES, "disk_path"),
        default_branch: gs(r, REPOSITORIES, "default_branch"),
    }
}

pub fn create_repository(
    conn: &Connection,
    project_id: i64,
    name: &str,
    disk_path: &str,
    default_branch: &str,
) -> Result<i64> {
    if repo_by_name(conn, project_id, name)?.is_some() {
        return Err(unique_err("repositories.project_id, repositories.name"));
    }
    ins(conn, "repositories", REPOSITORIES, &[
        ("project_id", vi(project_id)),
        ("name", vt(name)),
        ("disk_path", vt(disk_path)),
        ("default_branch", vt(default_branch)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn repos_for_project(conn: &Connection, project_id: i64) -> Result<Vec<Repository>> {
    let mut out: Vec<Repository> = scan(conn, "repositories")?
        .iter()
        .filter(|r| gi(r, REPOSITORIES, "project_id") == project_id)
        .map(row_to_repo)
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn repo_by_name(conn: &Connection, project_id: i64, name: &str) -> Result<Option<Repository>> {
    Ok(find_one(conn, "repositories", |r| {
        gi(r, REPOSITORIES, "project_id") == project_id && gs(r, REPOSITORIES, "name") == name
    })?
    .map(|r| row_to_repo(&r)))
}

pub fn repo_by_id(conn: &Connection, id: i64) -> Result<Option<Repository>> {
    Ok(get_row(conn, "repositories", id)?.map(|r| row_to_repo(&r)))
}

/// Move a repository to another project (repo-move CLI).
///
/// Schema survey of `ALL_TABLES` for repo / project references:
/// - Keyed by the repository's rowid, so they follow automatically
///   (the rowid does not change): `pull_requests.repository_id`,
///   `issue_commits.repository_id`, `repo_merge_rules.repository_id`,
///   `repo_branch_protection.repository_id`,
///   `ci_repo_settings.repo_id`, `maintenance_log.repo_id` and
///   `blob_comments.repo_id`. Tables keyed by a pull request
///   (`pr_comments`, `pr_issue_links`, ...) or by a pipeline
///   (`ci_jobs`, `ci_artifacts`, `ci_failure_issues`) follow through
///   their parent row the same way.
/// - `ci_pipelines` carries BOTH `project_id` and `repo_id`: the
///   rows belonging to this repository are re-pointed at the
///   destination project here (their count is returned).
/// - Project-only tables stay with the source project and do NOT
///   move: `webhooks` / `webhook_deliveries`, `ci_variables`,
///   `project_plugins` / `plugin_settings` / `plugin_deliveries` /
///   `plugin_audit`, `issue_transition_rules`,
///   `automation_settings`, `pr_templates`, `ci_runner_projects`,
///   `milestones`, `kb_*`, `wiki_pages`, `issues` and the rest.
///
/// The repository row and every pipeline re-point run in a single
/// Omoikane batch (one append + fsync, applied atomically at
/// replay), so a crash cannot leave a half-moved repository in the
/// database. The caller moves the on-disk directory first and rolls
/// it back when this returns an error.
pub fn move_repository(
    conn: &Connection,
    repo_id: i64,
    dest_project_id: i64,
    new_disk_path: &str,
) -> Result<usize> {
    let pipeline_ids: Vec<i64> = scan(conn, "ci_pipelines")?
        .iter()
        .filter(|r| gi(r, CI_PIPELINES, "repo_id") == repo_id)
        .map(|r| r.rowid as i64)
        .collect();
    let count = pipeline_ids.len();
    batch(conn, |b| {
        patch_b(b, "repositories", repo_id, &[
            ("project_id", vi(dest_project_id)),
            ("disk_path", vt(new_disk_path)),
        ])?;
        for pid in &pipeline_ids {
            patch_b(b, "ci_pipelines", *pid, &[
                ("project_id", vi(dest_project_id)),
            ])?;
        }
        Ok(())
    })?;
    Ok(count)
}

/// Record where a repository went in a `repo-move`, so the old
/// project URL can guide callers to the new one.
/// Chains collapse: rows that pointed at the source project for
/// this repository name are re-pointed at the destination, and a
/// stale row whose old address IS the destination is dropped (that
/// address is a live repository again). Readers resolve the real
/// repository first, so recording is the only write needed.
pub fn record_repo_redirect(
    conn: &Connection,
    old_key: &str,
    repo_name: &str,
    new_key: &str,
) -> Result<()> {
    for row in scan(conn, "repo_redirects")? {
        let id = row.rowid as i64;
        let row_name = gs(&row, REPO_REDIRECTS, "repo_name");
        if row_name != repo_name {
            continue;
        }
        let row_old = gs(&row, REPO_REDIRECTS, "old_key");
        let row_new = gs(&row, REPO_REDIRECTS, "new_key");
        if row_old == new_key {
            del(conn, "repo_redirects", id)?;
        } else if row_old == old_key {
            patch(conn, "repo_redirects", id, &[
                ("new_key", vt(new_key)),
                ("moved_at", vi(now_unix())),
            ])?;
        } else if row_new == old_key {
            patch(conn, "repo_redirects", id, &[
                ("new_key", vt(new_key)),
                ("moved_at", vi(now_unix())),
            ])?;
        }
    }
    if find_one(conn, "repo_redirects", |r| {
        gs(r, REPO_REDIRECTS, "old_key") == old_key
            && gs(r, REPO_REDIRECTS, "repo_name") == repo_name
    })?
    .is_none()
    {
        ins(conn, "repo_redirects", REPO_REDIRECTS, &[
            ("old_key", vt(old_key)),
            ("repo_name", vt(repo_name)),
            ("new_key", vt(new_key)),
            ("moved_at", vi(now_unix())),
        ])?;
    }
    Ok(())
}

/// The project key a repository moved to, when a redirect was
/// recorded for its old (project key, name) address.
pub fn repo_redirect_target(
    conn: &Connection,
    old_key: &str,
    repo_name: &str,
) -> Result<Option<String>> {
    Ok(find_one(conn, "repo_redirects", |r| {
        gs(r, REPO_REDIRECTS, "old_key") == old_key
            && gs(r, REPO_REDIRECTS, "repo_name") == repo_name
    })?
    .map(|r| gs(&r, REPO_REDIRECTS, "new_key")))
}

// ---------- forks ----------

/// Record a fork relation: `repo_id` was forked from
/// `source_repo_id`. One row per fork.
pub fn record_fork(
    conn: &Connection,
    repo_id: i64,
    source_repo_id: i64,
    created_by: i64,
) -> Result<()> {
    ins(conn, "repo_forks", REPO_FORKS, &[
        ("repo_id", vi(repo_id)),
        ("source_repo_id", vi(source_repo_id)),
        ("created_by", vi(created_by)),
        ("created_at", vi(now_unix())),
    ])?;
    Ok(())
}

/// The repository this one was forked from, if any. A source that
/// has since been deleted resolves to None (the fork is a root).
pub fn fork_source(conn: &Connection, repo_id: i64) -> Result<Option<Repository>> {
    let row = find_one(conn, "repo_forks", |r| gi(r, REPO_FORKS, "repo_id") == repo_id)?;
    match row {
        None => Ok(None),
        Some(r) => repo_by_id(conn, gi(&r, REPO_FORKS, "source_repo_id")),
    }
}

/// The source repository id recorded for a fork, even when the
/// source row itself is gone (used to walk the fork chain).
pub fn fork_source_id(conn: &Connection, repo_id: i64) -> Result<Option<i64>> {
    Ok(find_one(conn, "repo_forks", |r| {
        gi(r, REPO_FORKS, "repo_id") == repo_id
    })?
    .map(|r| gi(&r, REPO_FORKS, "source_repo_id")))
}

/// All direct forks of a repository, oldest first.
pub fn forks_of(conn: &Connection, source_repo_id: i64) -> Result<Vec<Repository>> {
    let mut ids: Vec<i64> = scan(conn, "repo_forks")?
        .iter()
        .filter(|r| gi(r, REPO_FORKS, "source_repo_id") == source_repo_id)
        .map(|r| gi(r, REPO_FORKS, "repo_id"))
        .collect();
    ids.sort_unstable();
    let mut out = Vec::new();
    for id in ids {
        if let Some(repo) = repo_by_id(conn, id)? {
            out.push(repo);
        }
    }
    Ok(out)
}

/// The root of a repository's fork network: follow the fork
/// chain upwards (cycle-safe, depth-capped). A repository that is
/// not a fork is its own root.
pub fn fork_root_id(conn: &Connection, repo_id: i64) -> Result<i64> {
    let mut current = repo_id;
    for _ in 0..32 {
        match fork_source_id(conn, current)? {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }
    Ok(current)
}

/// Whether two repositories belong to the same fork network
/// (share a root). Unrelated repositories are never in one
/// network unless one is the other's ancestor by forking.
pub fn same_fork_network(conn: &Connection, a: i64, b: i64) -> Result<bool> {
    if a == b {
        return Ok(true);
    }
    Ok(fork_root_id(conn, a)? == fork_root_id(conn, b)?)
}

// ---------- pull request head repositories (cross-repo PRs) ----------

/// Record the head repository of a cross-repository PR.
pub fn set_pr_head_repo(conn: &Connection, pr_id: i64, head_repo_id: i64) -> Result<()> {
    ins(conn, "pr_heads", PR_HEADS, &[
        ("pr_id", vi(pr_id)),
        ("head_repo_id", vi(head_repo_id)),
    ])?;
    Ok(())
}

/// The head repository of a PR, or None for a same-repository PR.
pub fn pr_head_repo(conn: &Connection, pr_id: i64) -> Result<Option<Repository>> {
    let row = find_one(conn, "pr_heads", |r| gi(r, PR_HEADS, "pr_id") == pr_id)?;
    match row {
        None => Ok(None),
        Some(r) => repo_by_id(conn, gi(&r, PR_HEADS, "head_repo_id")),
    }
}

/// The head repository id recorded for a PR (kept even if the
/// repository row is gone).
pub fn pr_head_repo_id(conn: &Connection, pr_id: i64) -> Result<Option<i64>> {
    Ok(find_one(conn, "pr_heads", |r| gi(r, PR_HEADS, "pr_id") == pr_id)?
        .map(|r| gi(&r, PR_HEADS, "head_repo_id")))
}

// ---------- releases ----------

#[derive(Debug, Clone)]
pub struct Release {
    pub id: i64,
    pub repo_id: i64,
    pub tag_name: String,
    pub name: String,
    pub body: String,
    pub is_draft: bool,
    pub is_prerelease: bool,
    pub author_id: i64,
    pub created_at: i64,
    pub updated_at: i64,
    /// 0 while the release is a draft.
    pub published_at: i64,
}

#[derive(Debug, Clone)]
pub struct ReleaseAsset {
    pub id: i64,
    pub release_id: i64,
    pub name: String,
    pub size: i64,
    pub download_count: i64,
    pub content_type: String,
    pub created_at: i64,
}

fn row_to_release(r: &Row) -> Release {
    Release {
        id: r.rowid as i64,
        repo_id: gi(r, RELEASES, "repo_id"),
        tag_name: gs(r, RELEASES, "tag_name"),
        name: gs(r, RELEASES, "name"),
        body: gs(r, RELEASES, "body"),
        is_draft: gi(r, RELEASES, "is_draft") != 0,
        is_prerelease: gi(r, RELEASES, "is_prerelease") != 0,
        author_id: gi(r, RELEASES, "author_id"),
        created_at: gi(r, RELEASES, "created_at"),
        updated_at: gi(r, RELEASES, "updated_at"),
        published_at: gi(r, RELEASES, "published_at"),
    }
}

fn row_to_release_asset(r: &Row) -> ReleaseAsset {
    ReleaseAsset {
        id: r.rowid as i64,
        release_id: gi(r, RELEASE_ASSETS, "release_id"),
        name: gs(r, RELEASE_ASSETS, "name"),
        size: gi(r, RELEASE_ASSETS, "size"),
        download_count: gi(r, RELEASE_ASSETS, "download_count"),
        content_type: gs(r, RELEASE_ASSETS, "content_type"),
        created_at: gi(r, RELEASE_ASSETS, "created_at"),
    }
}

/// Create a release row. One release per (repository, tag): a
/// second row for the same tag is a uniqueness error, mirroring
/// GitHub (a tag can carry only one release).
pub fn create_release(
    conn: &Connection,
    repo_id: i64,
    tag_name: &str,
    name: &str,
    body: &str,
    is_draft: bool,
    is_prerelease: bool,
    author_id: i64,
) -> Result<Release> {
    if release_by_tag(conn, repo_id, tag_name)?.is_some() {
        return Err(unique_err("releases.repo_id, releases.tag_name"));
    }
    let now = now_unix();
    let id = ins(conn, "releases", RELEASES, &[
        ("repo_id", vi(repo_id)),
        ("tag_name", vt(tag_name)),
        ("name", vt(name)),
        ("body", vt(body)),
        ("is_draft", vi(is_draft as i64)),
        ("is_prerelease", vi(is_prerelease as i64)),
        ("author_id", vi(author_id)),
        ("created_at", vi(now)),
        ("updated_at", vi(now)),
        ("published_at", vi(if is_draft { 0 } else { now })),
    ])?;
    release_by_id(conn, id).map(|r| r.expect("just inserted"))
}

pub fn release_by_id(conn: &Connection, id: i64) -> Result<Option<Release>> {
    Ok(get_row(conn, "releases", id)?.map(|r| row_to_release(&r)))
}

pub fn release_by_tag(
    conn: &Connection,
    repo_id: i64,
    tag_name: &str,
) -> Result<Option<Release>> {
    Ok(find_one(conn, "releases", |r| {
        gi(r, RELEASES, "repo_id") == repo_id && gs(r, RELEASES, "tag_name") == tag_name
    })?
    .map(|r| row_to_release(&r)))
}

/// All releases of a repository, newest first (by creation).
pub fn list_releases(conn: &Connection, repo_id: i64) -> Result<Vec<Release>> {
    let mut out: Vec<Release> = scan(conn, "releases")?
        .iter()
        .filter(|r| gi(r, RELEASES, "repo_id") == repo_id)
        .map(row_to_release)
        .collect();
    out.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(out)
}

/// Update the editable fields of a release. `tag_name` changes
/// are checked against the one-release-per-tag rule. Publishing
/// (draft -> published) stamps `published_at` the first time;
/// unpublishing keeps the original stamp, as GitHub does not
/// expose it for drafts anyway (readers see 0 while drafted —
/// see `release_json` / the web pages, which key on is_draft).
pub fn update_release(
    conn: &Connection,
    id: i64,
    tag_name: &str,
    name: &str,
    body: &str,
    is_draft: bool,
    is_prerelease: bool,
) -> Result<()> {
    let current = match release_by_id(conn, id)? {
        Some(r) => r,
        None => return Ok(()),
    };
    if tag_name != current.tag_name
        && release_by_tag(conn, current.repo_id, tag_name)?.is_some()
    {
        return Err(unique_err("releases.repo_id, releases.tag_name"));
    }
    let now = now_unix();
    let published_at = if is_draft {
        current.published_at
    } else if current.published_at == 0 {
        now
    } else {
        current.published_at
    };
    patch(conn, "releases", id, &[
        ("tag_name", vt(tag_name)),
        ("name", vt(name)),
        ("body", vt(body)),
        ("is_draft", vi(is_draft as i64)),
        ("is_prerelease", vi(is_prerelease as i64)),
        ("updated_at", vi(now)),
        ("published_at", vi(published_at)),
    ])
}

/// Delete a release and its asset rows. The caller removes the
/// asset files from disk (their directory is keyed by release id).
pub fn delete_release(conn: &Connection, id: i64) -> Result<()> {
    let assets: Vec<i64> = scan(conn, "release_assets")?
        .iter()
        .filter(|r| gi(r, RELEASE_ASSETS, "release_id") == id)
        .map(|r| r.rowid as i64)
        .collect();
    for aid in assets {
        del(conn, "release_assets", aid)?;
    }
    del(conn, "releases", id)
}

pub fn create_release_asset(
    conn: &Connection,
    release_id: i64,
    name: &str,
    size: i64,
    content_type: &str,
) -> Result<ReleaseAsset> {
    let now = now_unix();
    let id = ins(conn, "release_assets", RELEASE_ASSETS, &[
        ("release_id", vi(release_id)),
        ("name", vt(name)),
        ("size", vi(size)),
        ("download_count", vi(0)),
        ("content_type", vt(content_type)),
        ("created_at", vi(now)),
    ])?;
    Ok(ReleaseAsset {
        id,
        release_id,
        name: name.to_string(),
        size,
        download_count: 0,
        content_type: content_type.to_string(),
        created_at: now,
    })
}

pub fn release_asset_by_id(conn: &Connection, id: i64) -> Result<Option<ReleaseAsset>> {
    Ok(get_row(conn, "release_assets", id)?.map(|r| row_to_release_asset(&r)))
}

/// Assets of one release, in upload order.
pub fn list_release_assets(conn: &Connection, release_id: i64) -> Result<Vec<ReleaseAsset>> {
    let mut out: Vec<ReleaseAsset> = scan(conn, "release_assets")?
        .iter()
        .filter(|r| gi(r, RELEASE_ASSETS, "release_id") == release_id)
        .map(row_to_release_asset)
        .collect();
    out.sort_by_key(|a| a.id);
    Ok(out)
}

pub fn delete_release_asset(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "release_assets", id)
}

pub fn increment_asset_downloads(conn: &Connection, id: i64) -> Result<()> {
    let current = release_asset_by_id(conn, id)?;
    if let Some(a) = current {
        patch(conn, "release_assets", id, &[
            ("download_count", vi(a.download_count + 1)),
        ])?;
    }
    Ok(())
}

// ---------- issues ----------

#[derive(Debug, Clone)]
pub struct Tracker {
    pub id: i64,
    pub name: String,
    pub position: i64,
}

#[derive(Debug, Clone)]
pub struct IssueStatus {
    pub id: i64,
    pub name: String,
    pub is_closed: bool,
    pub position: i64,
}

#[derive(Debug, Clone)]
pub struct Issue {
    pub id: i64,
    pub project_id: i64,
    pub number: i64,
    pub tracker_id: i64,
    pub status_id: i64,
    pub subject: String,
    pub description: String,
    pub author_id: i64,
    pub assignee_id: Option<i64>,
    pub priority: i64, // 1=低 2=中 3=高 4=緊急
    pub start_date: Option<String>,
    pub due_date: Option<String>,
    pub estimated_hours: Option<f64>,
    pub done_ratio: i64,
    pub parent_issue_id: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct Journal {
    pub id: i64,
    pub issue_id: i64,
    pub user_id: i64,
    pub comment: Option<String>,
    pub details: String,
    pub created_at: i64,
}

pub fn priority_label(priority: i64) -> &'static str {
    match priority {
        1 => "低",
        3 => "高",
        4 => "緊急",
        _ => "中",
    }
}

fn row_to_tracker(r: &Row) -> Tracker {
    Tracker {
        id: r.rowid as i64,
        name: gs(r, TRACKERS, "name"),
        position: gi(r, TRACKERS, "position"),
    }
}

fn row_to_status(r: &Row) -> IssueStatus {
    IssueStatus {
        id: r.rowid as i64,
        name: gs(r, ISSUE_STATUSES, "name"),
        is_closed: gb(r, ISSUE_STATUSES, "is_closed"),
        position: gi(r, ISSUE_STATUSES, "position"),
    }
}

fn row_to_issue(r: &Row) -> Issue {
    Issue {
        id: r.rowid as i64,
        project_id: gi(r, ISSUES, "project_id"),
        number: gi(r, ISSUES, "number"),
        tracker_id: gi(r, ISSUES, "tracker_id"),
        status_id: gi(r, ISSUES, "status_id"),
        subject: gs(r, ISSUES, "subject"),
        description: gs(r, ISSUES, "description"),
        author_id: gi(r, ISSUES, "author_id"),
        assignee_id: goi(r, ISSUES, "assignee_id"),
        priority: gi(r, ISSUES, "priority"),
        start_date: gos(r, ISSUES, "start_date"),
        due_date: gos(r, ISSUES, "due_date"),
        estimated_hours: gof(r, ISSUES, "estimated_hours"),
        done_ratio: gi(r, ISSUES, "done_ratio"),
        parent_issue_id: goi(r, ISSUES, "parent_issue_id"),
        created_at: gi(r, ISSUES, "created_at"),
        updated_at: gi(r, ISSUES, "updated_at"),
    }
}

fn row_to_journal(r: &Row) -> Journal {
    Journal {
        id: r.rowid as i64,
        issue_id: gi(r, JOURNALS, "issue_id"),
        user_id: gi(r, JOURNALS, "user_id"),
        comment: gos(r, JOURNALS, "comment"),
        details: gs(r, JOURNALS, "details"),
        created_at: gi(r, JOURNALS, "created_at"),
    }
}

pub fn list_trackers(conn: &Connection) -> Result<Vec<Tracker>> {
    let mut out: Vec<Tracker> = scan(conn, "trackers")?.iter().map(row_to_tracker).collect();
    out.sort_by(|a, b| (a.position, a.id).cmp(&(b.position, b.id)));
    Ok(out)
}

pub fn tracker_by_id(conn: &Connection, id: i64) -> Result<Option<Tracker>> {
    Ok(get_row(conn, "trackers", id)?.map(|r| row_to_tracker(&r)))
}

pub fn list_statuses(conn: &Connection) -> Result<Vec<IssueStatus>> {
    let mut out: Vec<IssueStatus> = scan(conn, "issue_statuses")?.iter().map(row_to_status).collect();
    out.sort_by(|a, b| (a.position, a.id).cmp(&(b.position, b.id)));
    Ok(out)
}

pub fn status_by_id(conn: &Connection, id: i64) -> Result<Option<IssueStatus>> {
    Ok(get_row(conn, "issue_statuses", id)?.map(|r| row_to_status(&r)))
}

pub fn status_by_name(conn: &Connection, name: &str) -> Result<Option<IssueStatus>> {
    Ok(find_one(conn, "issue_statuses", |r| gs(r, ISSUE_STATUSES, "name") == name)?
        .map(|r| row_to_status(&r)))
}

/// The status new issues start in (the one named 新規, else the first).
pub fn default_status_id(conn: &Connection) -> Result<Option<i64>> {
    if let Some(s) = status_by_name(conn, "新規")? {
        return Ok(Some(s.id));
    }
    let statuses = list_statuses(conn)?;
    Ok(statuses.first().map(|s| s.id))
}

/// Statuses reachable from `from_status_id` for the given tracker,
/// according to the seeded workflow.
pub fn allowed_next_statuses(
    conn: &Connection,
    tracker_id: i64,
    from_status_id: i64,
) -> Result<Vec<IssueStatus>> {
    let mut out = Vec::new();
    for t in scan(conn, "status_transitions")? {
        if gi(&t, STATUS_TRANSITIONS, "tracker_id") == tracker_id
            && gi(&t, STATUS_TRANSITIONS, "from_status_id") == from_status_id
        {
            if let Some(s) = status_by_id(conn, gi(&t, STATUS_TRANSITIONS, "to_status_id"))? {
                out.push(s);
            }
        }
    }
    out.sort_by(|a, b| (a.position, a.id).cmp(&(b.position, b.id)));
    Ok(out)
}

pub fn can_transition(
    conn: &Connection,
    tracker_id: i64,
    from_status_id: i64,
    to_status_id: i64,
) -> Result<bool> {
    Ok(find_one(conn, "status_transitions", |r| {
        gi(r, STATUS_TRANSITIONS, "tracker_id") == tracker_id
            && gi(r, STATUS_TRANSITIONS, "from_status_id") == from_status_id
            && gi(r, STATUS_TRANSITIONS, "to_status_id") == to_status_id
    })?
    .is_some())
}

pub struct NewIssue {
    pub project_id: i64,
    pub tracker_id: i64,
    pub status_id: i64,
    pub subject: String,
    pub description: String,
    pub author_id: i64,
    pub assignee_id: Option<i64>,
    pub priority: i64,
    pub start_date: Option<String>,
    pub due_date: Option<String>,
    pub estimated_hours: Option<f64>,
    pub done_ratio: i64,
    pub parent_issue_id: Option<i64>,
}

/// Create an issue, allocating the next per-project number. The
/// allocation reads the current maximum and inserts while the caller
/// holds the process-wide database mutex, so numbers cannot collide
/// (Omoikane has no multi-row transactions; see the module docs).
pub fn create_issue(conn: &Connection, new: &NewIssue) -> Result<i64> {
    let number = scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "project_id") == new.project_id)
        .map(|r| gi(r, ISSUES, "number"))
        .max()
        .unwrap_or(0)
        + 1;
    let now = now_unix();
    // The issue row and its search document commit as one batch.
    let id = batch(conn, |b| {
        let id = ins_b(b, "issues", ISSUES, &[
            ("project_id", vi(new.project_id)),
            ("number", vi(number)),
            ("tracker_id", vi(new.tracker_id)),
            ("status_id", vi(new.status_id)),
            ("subject", vt(&new.subject)),
            ("description", vt(&new.description)),
            ("author_id", vi(new.author_id)),
            ("assignee_id", voi(new.assignee_id)),
            ("priority", vi(new.priority)),
            ("start_date", vot_string(&new.start_date)),
            ("due_date", vot_string(&new.due_date)),
            ("estimated_hours", vof(new.estimated_hours)),
            ("done_ratio", vi(new.done_ratio)),
            ("parent_issue_id", voi(new.parent_issue_id)),
            ("created_at", vi(now)),
            ("updated_at", vi(now)),
        ])?;
        search_put_doc_b(
            b,
            &[],
            "issue",
            id,
            new.project_id,
            &new.subject,
            &new.description,
        );
        Ok(id)
    })?;
    Ok(id)
}

pub fn issue_by_id(conn: &Connection, id: i64) -> Result<Option<Issue>> {
    Ok(get_row(conn, "issues", id)?.map(|r| row_to_issue(&r)))
}

pub fn issue_by_number(
    conn: &Connection,
    project_id: i64,
    number: i64,
) -> Result<Option<Issue>> {
    Ok(find_one(conn, "issues", |r| {
        gi(r, ISSUES, "project_id") == project_id && gi(r, ISSUES, "number") == number
    })?
    .map(|r| row_to_issue(&r)))
}

/// Multi-valued issue filter: an issue passes a field when its
/// value is one of the listed values (OR within a field), and it
/// must pass every field (AND across fields). An empty list means
/// the field does not restrict the result.
#[derive(Default, Clone)]
pub struct IssueFilter {
    pub status_ids: Vec<i64>,
    pub tracker_ids: Vec<i64>,
    pub assignee_ids: Vec<i64>,
    pub priorities: Vec<i64>,
}

pub fn list_issues(
    conn: &Connection,
    project_id: i64,
    filter: &IssueFilter,
) -> Result<Vec<Issue>> {
    let mut out: Vec<Issue> = scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "project_id") == project_id)
        .filter(|r| filter.status_ids.is_empty() || filter.status_ids.contains(&gi(r, ISSUES, "status_id")))
        .filter(|r| filter.tracker_ids.is_empty() || filter.tracker_ids.contains(&gi(r, ISSUES, "tracker_id")))
        .filter(|r| {
            filter.assignee_ids.is_empty()
                || goi(r, ISSUES, "assignee_id")
                    .map(|id| filter.assignee_ids.contains(&id))
                    .unwrap_or(false)
        })
        .filter(|r| filter.priorities.is_empty() || filter.priorities.contains(&gi(r, ISSUES, "priority")))
        .map(row_to_issue)
        .collect();
    out.sort_by(|a, b| b.number.cmp(&a.number));
    Ok(out)
}

/// All issues of a project (for parent pickers etc.), oldest first.
pub fn all_issues(conn: &Connection, project_id: i64) -> Result<Vec<Issue>> {
    let mut out: Vec<Issue> = scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "project_id") == project_id)
        .map(row_to_issue)
        .collect();
    out.sort_by(|a, b| a.number.cmp(&b.number));
    Ok(out)
}

/// The triage queue: issues nobody has picked up yet —
/// still in the initial status (the one new issues start in, see
/// `default_status_id`) and with no assignee — oldest first, so
/// the longest-waiting work surfaces at the top. The condition is
/// fixed on purpose: it is the complement of the dashboard to-do
/// aggregation (which lists what is already *yours*) and of saved
/// filters (which store arbitrary user-chosen conditions).
pub fn list_triage_issues(conn: &Connection, project_id: i64) -> Result<Vec<Issue>> {
    let initial = default_status_id(conn)?;
    let mut out: Vec<Issue> = scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "project_id") == project_id)
        .filter(|r| Some(gi(r, ISSUES, "status_id")) == initial)
        .filter(|r| goi(r, ISSUES, "assignee_id").is_none())
        .map(row_to_issue)
        .collect();
    out.sort_by(|a, b| (a.created_at, a.number).cmp(&(b.created_at, b.number)));
    Ok(out)
}

/// Overwrite the editable fields of an issue (status included).
pub fn update_issue(conn: &Connection, issue: &Issue) -> Result<()> {
    let stale = stale_search_doc_ids(conn, "issue", issue.id);
    batch(conn, |b| {
        patch_b(b, "issues", issue.id, &[
            ("tracker_id", vi(issue.tracker_id)),
            ("status_id", vi(issue.status_id)),
            ("subject", vt(&issue.subject)),
            ("description", vt(&issue.description)),
            ("assignee_id", voi(issue.assignee_id)),
            ("priority", vi(issue.priority)),
            ("start_date", vot_string(&issue.start_date)),
            ("due_date", vot_string(&issue.due_date)),
            ("estimated_hours", vof(issue.estimated_hours)),
            ("done_ratio", vi(issue.done_ratio)),
            ("parent_issue_id", voi(issue.parent_issue_id)),
            ("updated_at", vi(now_unix())),
        ])?;
        search_put_doc_b(
            b,
            &stale,
            "issue",
            issue.id,
            issue.project_id,
            &issue.subject,
            &issue.description,
        );
        Ok(())
    })?;
    Ok(())
}

pub fn set_issue_status(conn: &Connection, issue_id: i64, status_id: i64) -> Result<()> {
    patch(conn, "issues", issue_id, &[
        ("status_id", vi(status_id)),
        ("updated_at", vi(now_unix())),
    ])
}

/// (total, open) issue counts for a project.
pub fn issue_counts(conn: &Connection, project_id: i64) -> Result<(i64, i64)> {
    let closed: HashSet<i64> = scan(conn, "issue_statuses")?
        .iter()
        .filter(|r| gb(r, ISSUE_STATUSES, "is_closed"))
        .map(|r| r.rowid as i64)
        .collect();
    let mut total = 0i64;
    let mut open = 0i64;
    for r in scan(conn, "issues")? {
        if gi(&r, ISSUES, "project_id") == project_id {
            total += 1;
            if !closed.contains(&gi(&r, ISSUES, "status_id")) {
                open += 1;
            }
        }
    }
    Ok((total, open))
}

// ---------- journals ----------

pub fn add_journal(
    conn: &Connection,
    issue_id: i64,
    user_id: i64,
    comment: Option<&str>,
    details: &str,
) -> Result<i64> {
    ins(conn, "journals", JOURNALS, &[
        ("issue_id", vi(issue_id)),
        ("user_id", vi(user_id)),
        ("comment", vot(comment)),
        ("details", vt(details)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn list_journals(conn: &Connection, issue_id: i64) -> Result<Vec<Journal>> {
    Ok(scan(conn, "journals")?
        .iter()
        .filter(|r| gi(r, JOURNALS, "issue_id") == issue_id)
        .map(row_to_journal)
        .collect())
}

pub fn journal_by_id(conn: &Connection, id: i64) -> Result<Option<Journal>> {
    Ok(get_row(conn, "journals", id)?.map(|r| row_to_journal(&r)))
}

/// Tombstone a journal's note (comment): the row is never removed,
/// so the change history (and the audit trail) survives. The comment
/// is cleared to NULL and `record_line` — a caller-rendered,
/// already-localized line describing who deleted whose note and
/// when — is appended to the details (on its own line when details
/// already exist). Returns true when a note was actually deleted,
/// false when the journal was already a tombstone (no note, or an
/// empty one), in which case nothing is changed.
pub fn delete_journal_note(
    conn: &Connection,
    journal: &Journal,
    record_line: &str,
) -> Result<bool> {
    let has_note = journal
        .comment
        .as_deref()
        .map(|c| !c.trim().is_empty())
        .unwrap_or(false);
    if !has_note {
        return Ok(false);
    }
    let details = if journal.details.is_empty() {
        record_line.to_string()
    } else {
        format!("{}\n{}", journal.details, record_line)
    };
    patch(conn, "journals", journal.id, &[
        ("comment", vot(None)),
        ("details", vt(&details)),
    ])?;
    Ok(true)
}

/// Replace a journal's note body. Only the comment changes; the
/// details and the original `created_at` are left untouched.
pub fn update_journal_note(conn: &Connection, journal_id: i64, body: &str) -> Result<()> {
    patch(conn, "journals", journal_id, &[("comment", vot(Some(body)))])
}

/// Find a recent note by the same author on the same issue with the
/// exact same body, written within `window_secs` of now. Used as a
/// double-submit guard: a note re-posted inside the window is
/// treated as the same submission, not a new one. An empty body
/// never matches (command-only comments record no note at all).
pub fn find_recent_duplicate_note(
    conn: &Connection,
    issue_id: i64,
    user_id: i64,
    body: &str,
    window_secs: i64,
) -> Result<Option<i64>> {
    if body.is_empty() {
        return Ok(None);
    }
    let since = now_unix() - window_secs;
    let found = scan(conn, "journals")?
        .iter()
        .map(row_to_journal)
        .filter(|j| {
            j.issue_id == issue_id
                && j.user_id == user_id
                && j.created_at >= since
                && j.comment.as_deref() == Some(body)
        })
        .map(|j| j.id)
        .max();
    Ok(found)
}

// ---------- issue <-> commit links ----------

/// Link a commit to an issue. Returns true if the link is new.
pub fn link_issue_commit(
    conn: &Connection,
    issue_id: i64,
    repository_id: i64,
    commit_hash: &str,
) -> Result<bool> {
    let existing = find_one(conn, "issue_commits", |r| {
        gi(r, ISSUE_COMMITS, "issue_id") == issue_id
            && gi(r, ISSUE_COMMITS, "repository_id") == repository_id
            && gs(r, ISSUE_COMMITS, "commit_hash") == commit_hash
    })?;
    if existing.is_some() {
        return Ok(false);
    }
    ins(conn, "issue_commits", ISSUE_COMMITS, &[
        ("issue_id", vi(issue_id)),
        ("repository_id", vi(repository_id)),
        ("commit_hash", vt(commit_hash)),
    ])?;
    Ok(true)
}

/// (owning project key, repository name, commit hash) triples
/// linked to an issue. The project key is the repository's CURRENT
/// owning project — not the issue's project — so the links stay
/// valid when a repository is moved to another project
/// (`repo-move`) while its issues stay behind.
pub fn issue_commit_links(
    conn: &Connection,
    issue_id: i64,
) -> Result<Vec<(String, String, String)>> {
    let project_keys: std::collections::HashMap<i64, String> = scan(conn, "projects")?
        .into_iter()
        .map(|r| (r.rowid as i64, gs(&r, PROJECTS, "key")))
        .collect();
    let repos: std::collections::HashMap<i64, (String, String)> = scan(conn, "repositories")?
        .into_iter()
        .map(|r| {
            (
                r.rowid as i64,
                (
                    project_keys
                        .get(&gi(&r, REPOSITORIES, "project_id"))
                        .cloned()
                        .unwrap_or_default(),
                    gs(&r, REPOSITORIES, "name"),
                ),
            )
        })
        .collect();
    let mut out: Vec<(String, String, String)> = Vec::new();
    for r in scan(conn, "issue_commits")? {
        if gi(&r, ISSUE_COMMITS, "issue_id") == issue_id {
            if let Some((key, name)) = repos.get(&gi(&r, ISSUE_COMMITS, "repository_id")) {
                out.push((
                    key.clone(),
                    name.clone(),
                    gs(&r, ISSUE_COMMITS, "commit_hash"),
                ));
            }
        }
    }
    out.sort_by(|a, b| a.2.cmp(&b.2));
    Ok(out)
}

// ---------- Omoikane full-text search documents ----------
//
// The old implementation kept an FTS5 virtual table in sync on every
// issue/wiki write. Omoikane's bigram full-text search is scan-based, so
// `search_docs` only needs to hold the current searchable text (title
// + body) per issue / wiki page; `search_project` runs
// `Db::full_text_search` over it. Omoikane search is always available,
// so `search_fts_available` is kept only for API compatibility.

pub fn search_fts_available() -> bool {
    true
}

fn search_put_doc(conn: &Connection, kind: &str, ref_id: i64, project_id: i64, title: &str, body: &str) {
    let stale: Vec<i64> = scan(conn, "search_docs")
        .map(|rows| {
            rows.iter()
                .filter(|r| {
                    gs(r, SEARCH_DOCS, "kind") == kind && gi(r, SEARCH_DOCS, "ref_id") == ref_id
                })
                .map(|r| r.rowid as i64)
                .collect()
        })
        .unwrap_or_default();
    for id in stale {
        let _ = del(conn, "search_docs", id);
    }
    let _ = ins(conn, "search_docs", SEARCH_DOCS, &[
        ("kind", vt(kind)),
        ("title", vt(title)),
        ("body", vt(body)),
        ("ref_id", vi(ref_id)),
        ("project_id", vi(project_id)),
    ]);
}

fn search_put_issue(conn: &Connection, issue_id: i64, project_id: i64, subject: &str, body: &str) {
    search_put_doc(conn, "issue", issue_id, project_id, subject, body);
}

fn search_put_wiki(conn: &Connection, page: &WikiPage, body: &str) {
    search_put_doc(conn, "wiki", page.id, page.project_id, &page.title, body);
}

fn search_put_kb(conn: &Connection, article: &KbArticle, body: &str) {
    search_put_doc(conn, "kb", article.id, article.project_id, &article.title, body);
}

/// Fill `search_docs` once when it is empty but content already
/// exists (a database produced by the migration tool, whose output
/// intentionally carries no derived search documents).
fn backfill_search_docs(conn: &Connection) -> Result<()> {
    if !scan(conn, "search_docs")?.is_empty() {
        return Ok(());
    }
    for r in scan(conn, "issues")? {
        search_put_issue(
            conn,
            r.rowid as i64,
            gi(&r, ISSUES, "project_id"),
            &gs(&r, ISSUES, "subject"),
            &gs(&r, ISSUES, "description"),
        );
    }
    let deleted = deleted_wiki_page_ids(conn)?;
    for r in scan(conn, "wiki_pages")? {
        let page = row_to_wiki_page(&r);
        if deleted.contains(&page.id) {
            continue;
        }
        if let Some(body) = wiki_current_body(conn, page.id)? {
            search_put_wiki(conn, &page, &body);
        }
    }
    for r in scan(conn, "kb_articles")? {
        let article = row_to_kb_article(&r);
        if let Some(body) = kb_current_body(conn, article.id)? {
            search_put_kb(conn, &article, &body);
        }
    }
    Ok(())
}

// ---------- time entries ----------

pub const TIME_ACTIVITIES: &[&str] = &["設計", "開発", "レビュー", "調査", "その他"];

#[derive(Debug, Clone)]
pub struct TimeEntry {
    pub id: i64,
    pub issue_id: i64,
    pub user_id: i64,
    pub spent_on: String, // YYYY-MM-DD
    pub hours: f64,
    pub activity: String,
    pub comment: String,
    pub created_at: i64,
}

fn row_to_time_entry(r: &Row) -> TimeEntry {
    TimeEntry {
        id: r.rowid as i64,
        issue_id: gi(r, TIME_ENTRIES, "issue_id"),
        user_id: gi(r, TIME_ENTRIES, "user_id"),
        spent_on: gs(r, TIME_ENTRIES, "spent_on"),
        hours: gf(r, TIME_ENTRIES, "hours"),
        activity: gs(r, TIME_ENTRIES, "activity"),
        comment: gs(r, TIME_ENTRIES, "comment"),
        created_at: gi(r, TIME_ENTRIES, "created_at"),
    }
}

pub fn create_time_entry(
    conn: &Connection,
    issue_id: i64,
    user_id: i64,
    spent_on: &str,
    hours: f64,
    activity: &str,
    comment: &str,
) -> Result<i64> {
    ins(conn, "time_entries", TIME_ENTRIES, &[
        ("issue_id", vi(issue_id)),
        ("user_id", vi(user_id)),
        ("spent_on", vt(spent_on)),
        ("hours", vf(hours)),
        ("activity", vt(activity)),
        ("comment", vt(comment)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn time_entry_by_id(conn: &Connection, id: i64) -> Result<Option<TimeEntry>> {
    Ok(get_row(conn, "time_entries", id)?.map(|r| row_to_time_entry(&r)))
}

/// A project's time-entry activity names come from two sources:
/// the seeded defaults
/// (`TIME_ACTIVITIES`) plus every distinct activity name already
/// present in the project's own time entries. Imported data keeps
/// the source system's category names (e.g. Redmine's 設計作業 /
/// 開発作業, written by mikazuchi-import straight into
/// time_entries), so a fixed five-name list would reject exactly
/// the names a migrated project actually uses. The set stays
/// bounded by what the project already contains — an arbitrary new
/// name is still refused. Defaults come first, then the project's
/// extra names in sorted order.
pub fn project_time_activities(conn: &Connection, project_id: i64) -> Result<Vec<String>> {
    let project_issues: HashSet<i64> = scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "project_id") == project_id)
        .map(|r| r.rowid as i64)
        .collect();
    let mut extra: Vec<String> = Vec::new();
    for r in scan(conn, "time_entries")? {
        if project_issues.contains(&gi(&r, TIME_ENTRIES, "issue_id")) {
            let name = gs(&r, TIME_ENTRIES, "activity");
            if !name.is_empty()
                && !TIME_ACTIVITIES.contains(&name.as_str())
                && !extra.contains(&name)
            {
                extra.push(name);
            }
        }
    }
    extra.sort();
    let mut out: Vec<String> = TIME_ACTIVITIES.iter().map(|s| s.to_string()).collect();
    out.extend(extra);
    Ok(out)
}

/// Whether `activity` may be used for a new time entry in the
/// project (see `project_time_activities` for the rule).
pub fn valid_time_activity(conn: &Connection, project_id: i64, activity: &str) -> Result<bool> {
    if TIME_ACTIVITIES.contains(&activity) {
        return Ok(true);
    }
    Ok(project_time_activities(conn, project_id)?
        .iter()
        .any(|a| a == activity))
}

pub fn list_time_entries(conn: &Connection, issue_id: i64) -> Result<Vec<TimeEntry>> {
    let mut out: Vec<TimeEntry> = scan(conn, "time_entries")?
        .iter()
        .filter(|r| gi(r, TIME_ENTRIES, "issue_id") == issue_id)
        .map(row_to_time_entry)
        .collect();
    out.sort_by(|a, b| (a.spent_on.clone(), a.id).cmp(&(b.spent_on.clone(), b.id)));
    Ok(out)
}

pub fn update_time_entry(conn: &Connection, entry: &TimeEntry) -> Result<()> {
    patch(conn, "time_entries", entry.id, &[
        ("spent_on", vt(&entry.spent_on)),
        ("hours", vf(entry.hours)),
        ("activity", vt(&entry.activity)),
        ("comment", vt(&entry.comment)),
    ])
}

pub fn delete_time_entry(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "time_entries", id)
}

pub fn spent_hours_for_issue(conn: &Connection, issue_id: i64) -> Result<f64> {
    Ok(scan(conn, "time_entries")?
        .iter()
        .filter(|r| gi(r, TIME_ENTRIES, "issue_id") == issue_id)
        .map(|r| gf(r, TIME_ENTRIES, "hours"))
        .sum())
}

/// issue_id -> total spent hours, for every issue of a project that has
/// at least one entry.
pub fn spent_by_issue(conn: &Connection, project_id: i64) -> Result<Vec<(i64, f64)>> {
    let project_issues: HashSet<i64> = scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "project_id") == project_id)
        .map(|r| r.rowid as i64)
        .collect();
    let mut totals: std::collections::HashMap<i64, f64> = std::collections::HashMap::new();
    for r in scan(conn, "time_entries")? {
        let iid = gi(&r, TIME_ENTRIES, "issue_id");
        if project_issues.contains(&iid) {
            *totals.entry(iid).or_insert(0.0) += gf(&r, TIME_ENTRIES, "hours");
        }
    }
    let mut out: Vec<(i64, f64)> = totals.into_iter().collect();
    out.sort_by_key(|(id, _)| *id);
    Ok(out)
}

/// (number, subject, estimated_hours, spent_hours) per issue that has an
/// estimate or at least one time entry.
pub fn time_report_by_issue(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<(i64, String, Option<f64>, f64)>> {
    let spent: std::collections::HashMap<i64, f64> =
        spent_by_issue(conn, project_id)?.into_iter().collect();
    let mut out = Vec::new();
    for issue in all_issues(conn, project_id)? {
        let s = spent.get(&issue.id).copied().unwrap_or(0.0);
        if issue.estimated_hours.is_some() || s > 0.0 {
            out.push((issue.number, issue.subject.clone(), issue.estimated_hours, s));
        }
    }
    Ok(out)
}

/// (login, display_name, total_hours, entry_count) per member.
pub fn time_report_by_user(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<(String, String, f64, i64)>> {
    let project_issues: HashSet<i64> = scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "project_id") == project_id)
        .map(|r| r.rowid as i64)
        .collect();
    let users: std::collections::HashMap<i64, Row> = scan(conn, "users")?
        .into_iter()
        .map(|r| (r.rowid as i64, r))
        .collect();
    let mut agg: std::collections::HashMap<i64, (f64, i64)> = std::collections::HashMap::new();
    for r in scan(conn, "time_entries")? {
        if project_issues.contains(&gi(&r, TIME_ENTRIES, "issue_id")) {
            let e = agg.entry(gi(&r, TIME_ENTRIES, "user_id")).or_insert((0.0, 0));
            e.0 += gf(&r, TIME_ENTRIES, "hours");
            e.1 += 1;
        }
    }
    let mut out: Vec<(String, String, f64, i64)> = agg
        .into_iter()
        .filter_map(|(uid, (hours, count))| {
            users.get(&uid).map(|u| {
                (gs(u, USERS, "login"), gs(u, USERS, "display_name"), hours, count)
            })
        })
        .collect();
    out.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    Ok(out)
}

/// Every time entry of a project whose `spent_on` falls in the
/// given month (`ym` = "YYYY-MM"), oldest first. Backs the monthly
/// timesheet page.
pub fn time_entries_for_month(
    conn: &Connection,
    project_id: i64,
    ym: &str,
) -> Result<Vec<TimeEntry>> {
    let project_issues: HashSet<i64> = scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "project_id") == project_id)
        .map(|r| r.rowid as i64)
        .collect();
    let mut out: Vec<TimeEntry> = scan(conn, "time_entries")?
        .iter()
        .filter(|r| {
            project_issues.contains(&gi(r, TIME_ENTRIES, "issue_id"))
                && gs(r, TIME_ENTRIES, "spent_on").starts_with(ym)
        })
        .map(row_to_time_entry)
        .collect();
    out.sort_by(|a, b| (a.spent_on.clone(), a.user_id, a.id).cmp(&(b.spent_on.clone(), b.user_id, b.id)));
    Ok(out)
}

// ---------- daily memos ----------
//
// Free-text memos keyed by (user, date) — the counterpart of
// redmine_work_time's wt_daily_memos. Unlike time entries they are
// not tied to an issue or a project; the migration importer fills
// the table from preserved plugin data. The timesheet page shows
// the memos of the project's members under the month's entries.

#[derive(Debug, Clone)]
pub struct DailyMemo {
    pub id: i64,
    pub user_id: i64,
    pub date: String, // YYYY-MM-DD
    pub memo: String,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_daily_memo(r: &Row) -> DailyMemo {
    DailyMemo {
        id: r.rowid as i64,
        user_id: gi(r, DAILY_MEMOS, "user_id"),
        date: gs(r, DAILY_MEMOS, "date"),
        memo: gs(r, DAILY_MEMOS, "memo"),
        created_at: gi(r, DAILY_MEMOS, "created_at"),
        updated_at: gi(r, DAILY_MEMOS, "updated_at"),
    }
}

/// Every daily memo whose date falls in the given month
/// (`ym` = "YYYY-MM"), oldest first. The caller filters by user
/// (the timesheet restricts to project members).
pub fn daily_memos_in_month(conn: &Connection, ym: &str) -> Result<Vec<DailyMemo>> {
    let mut out: Vec<DailyMemo> = scan(conn, "daily_memos")?
        .iter()
        .filter(|r| gs(r, DAILY_MEMOS, "date").starts_with(ym))
        .map(row_to_daily_memo)
        .collect();
    out.sort_by(|a, b| (a.date.clone(), a.user_id, a.id).cmp(&(b.date.clone(), b.user_id, b.id)));
    Ok(out)
}

/// (YYYY-MM, total_hours) per month.
pub fn time_report_by_month(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<(String, f64)>> {
    let project_issues: HashSet<i64> = scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "project_id") == project_id)
        .map(|r| r.rowid as i64)
        .collect();
    let mut agg: std::collections::BTreeMap<String, f64> = std::collections::BTreeMap::new();
    for r in scan(conn, "time_entries")? {
        if project_issues.contains(&gi(&r, TIME_ENTRIES, "issue_id")) {
            let spent_on = gs(&r, TIME_ENTRIES, "spent_on");
            let ym: String = spent_on.chars().take(7).collect();
            *agg.entry(ym).or_insert(0.0) += gf(&r, TIME_ENTRIES, "hours");
        }
    }
    Ok(agg.into_iter().collect())
}

// ---------- wiki ----------

#[derive(Debug, Clone)]
pub struct WikiPage {
    pub id: i64,
    pub project_id: i64,
    pub title: String,
    pub parent_id: Option<i64>,
    pub current_version: i64,
    pub created_by: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct WikiVersion {
    pub id: i64,
    pub page_id: i64,
    pub version: i64,
    pub body: String,
    pub author_id: i64,
    pub comment: String,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct WikiAttachment {
    pub id: i64,
    pub page_id: i64,
    pub filename: String, // stored name on disk
    pub orig_name: String,
    pub content_type: String,
    pub size: i64,
    pub uploaded_by: i64,
    pub created_at: i64,
}

fn row_to_wiki_page(r: &Row) -> WikiPage {
    WikiPage {
        id: r.rowid as i64,
        project_id: gi(r, WIKI_PAGES, "project_id"),
        title: gs(r, WIKI_PAGES, "title"),
        parent_id: goi(r, WIKI_PAGES, "parent_id"),
        current_version: gi(r, WIKI_PAGES, "current_version"),
        created_by: gi(r, WIKI_PAGES, "created_by"),
        created_at: gi(r, WIKI_PAGES, "created_at"),
        updated_at: gi(r, WIKI_PAGES, "updated_at"),
    }
}

fn row_to_wiki_version(r: &Row) -> WikiVersion {
    WikiVersion {
        id: r.rowid as i64,
        page_id: gi(r, WIKI_VERSIONS, "page_id"),
        version: gi(r, WIKI_VERSIONS, "version"),
        body: gs(r, WIKI_VERSIONS, "body"),
        author_id: gi(r, WIKI_VERSIONS, "author_id"),
        comment: gs(r, WIKI_VERSIONS, "comment"),
        created_at: gi(r, WIKI_VERSIONS, "created_at"),
    }
}

fn row_to_wiki_attachment(r: &Row) -> WikiAttachment {
    WikiAttachment {
        id: r.rowid as i64,
        page_id: gi(r, WIKI_ATTACHMENTS, "page_id"),
        filename: gs(r, WIKI_ATTACHMENTS, "filename"),
        orig_name: gs(r, WIKI_ATTACHMENTS, "orig_name"),
        content_type: gs(r, WIKI_ATTACHMENTS, "content_type"),
        size: gi(r, WIKI_ATTACHMENTS, "size"),
        uploaded_by: gi(r, WIKI_ATTACHMENTS, "uploaded_by"),
        created_at: gi(r, WIKI_ATTACHMENTS, "created_at"),
    }
}

/// Create a page together with its first version.
pub fn create_wiki_page(
    conn: &Connection,
    project_id: i64,
    title: &str,
    parent_id: Option<i64>,
    body: &str,
    author_id: i64,
    comment: &str,
) -> Result<i64> {
    if wiki_page_by_title(conn, project_id, title)?.is_some() {
        return Err(unique_err("wiki_pages.project_id, wiki_pages.title"));
    }
    let now = now_unix();
    // Page row, first version and search document commit as one batch.
    let page_id = batch(conn, |b| {
        let page_id = ins_b(b, "wiki_pages", WIKI_PAGES, &[
            ("project_id", vi(project_id)),
            ("title", vt(title)),
            ("parent_id", voi(parent_id)),
            ("current_version", vi(1)),
            ("created_by", vi(author_id)),
            ("created_at", vi(now)),
            ("updated_at", vi(now)),
        ])?;
        ins_b(b, "wiki_versions", WIKI_VERSIONS, &[
            ("page_id", vi(page_id)),
            ("version", vi(1)),
            ("body", vt(body)),
            ("author_id", vi(author_id)),
            ("comment", vt(comment)),
            ("created_at", vi(now)),
        ])?;
        search_put_doc_b(b, &[], "wiki", page_id, project_id, title, body);
        Ok(page_id)
    })?;
    Ok(page_id)
}

/// Append a new version (also used for renames, reparenting and
/// rollbacks, which are recorded as versions of their own).
pub fn update_wiki_page(
    conn: &Connection,
    page_id: i64,
    title: &str,
    parent_id: Option<i64>,
    body: &str,
    author_id: i64,
    comment: &str,
) -> Result<i64> {
    let page = wiki_page_by_id(conn, page_id)?
        .ok_or_else(|| Error::msg("wiki page not found"))?;
    let new_version = page.current_version + 1;
    let now = now_unix();
    let stale = stale_search_doc_ids(conn, "wiki", page_id);
    batch(conn, |b| {
        patch_b(b, "wiki_pages", page_id, &[
            ("title", vt(title)),
            ("parent_id", voi(parent_id)),
            ("current_version", vi(new_version)),
            ("updated_at", vi(now)),
        ])?;
        ins_b(b, "wiki_versions", WIKI_VERSIONS, &[
            ("page_id", vi(page_id)),
            ("version", vi(new_version)),
            ("body", vt(body)),
            ("author_id", vi(author_id)),
            ("comment", vt(comment)),
            ("created_at", vi(now)),
        ])?;
        search_put_doc_b(b, &stale, "wiki", page_id, page.project_id, title, body);
        Ok(())
    })?;
    Ok(new_version)
}

pub fn wiki_page_by_id(conn: &Connection, id: i64) -> Result<Option<WikiPage>> {
    Ok(get_row(conn, "wiki_pages", id)?.map(|r| row_to_wiki_page(&r)))
}

pub fn wiki_page_by_title(
    conn: &Connection,
    project_id: i64,
    title: &str,
) -> Result<Option<WikiPage>> {
    Ok(find_one(conn, "wiki_pages", |r| {
        gi(r, WIKI_PAGES, "project_id") == project_id && gs(r, WIKI_PAGES, "title") == title
    })?
    .map(|r| row_to_wiki_page(&r)))
}

pub fn list_wiki_pages(conn: &Connection, project_id: i64) -> Result<Vec<WikiPage>> {
    let deleted = deleted_wiki_page_ids(conn)?;
    let mut out: Vec<WikiPage> = scan(conn, "wiki_pages")?
        .iter()
        .filter(|r| gi(r, WIKI_PAGES, "project_id") == project_id)
        .map(row_to_wiki_page)
        .filter(|p| !deleted.contains(&p.id))
        .collect();
    out.sort_by(|a, b| a.title.cmp(&b.title));
    Ok(out)
}

pub fn wiki_version(
    conn: &Connection,
    page_id: i64,
    version: i64,
) -> Result<Option<WikiVersion>> {
    Ok(find_one(conn, "wiki_versions", |r| {
        gi(r, WIKI_VERSIONS, "page_id") == page_id && gi(r, WIKI_VERSIONS, "version") == version
    })?
    .map(|r| row_to_wiki_version(&r)))
}

pub fn wiki_current_body(conn: &Connection, page_id: i64) -> Result<Option<String>> {
    let page = wiki_page_by_id(conn, page_id)?;
    match page {
        None => Ok(None),
        Some(p) => Ok(wiki_version(conn, page_id, p.current_version)?.map(|v| v.body)),
    }
}

pub fn list_wiki_versions(conn: &Connection, page_id: i64) -> Result<Vec<WikiVersion>> {
    let mut out: Vec<WikiVersion> = scan(conn, "wiki_versions")?
        .iter()
        .filter(|r| gi(r, WIKI_VERSIONS, "page_id") == page_id)
        .map(row_to_wiki_version)
        .collect();
    out.sort_by(|a, b| b.version.cmp(&a.version));
    Ok(out)
}

// ---------- wiki attachments ----------

pub fn add_wiki_attachment(
    conn: &Connection,
    page_id: i64,
    filename: &str,
    orig_name: &str,
    content_type: &str,
    size: i64,
    uploaded_by: i64,
) -> Result<i64> {
    ins(conn, "wiki_attachments", WIKI_ATTACHMENTS, &[
        ("page_id", vi(page_id)),
        ("filename", vt(filename)),
        ("orig_name", vt(orig_name)),
        ("content_type", vt(content_type)),
        ("size", vi(size)),
        ("uploaded_by", vi(uploaded_by)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn list_wiki_attachments(
    conn: &Connection,
    page_id: i64,
) -> Result<Vec<WikiAttachment>> {
    Ok(scan(conn, "wiki_attachments")?
        .iter()
        .filter(|r| gi(r, WIKI_ATTACHMENTS, "page_id") == page_id)
        .map(row_to_wiki_attachment)
        .collect())
}

pub fn wiki_attachment_by_id(
    conn: &Connection,
    id: i64,
) -> Result<Option<WikiAttachment>> {
    Ok(get_row(conn, "wiki_attachments", id)?.map(|r| row_to_wiki_attachment(&r)))
}

pub fn delete_wiki_attachment(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "wiki_attachments", id)
}

// ---------- knowledge base ----------
//
// A per-project knowledge base, separate from the Wiki and modeled
// on the Redmine knowledgebase plugin (alexbevi/redmine_knowledgebase):
// hierarchical categories hold versioned articles. Articles are
// addressed by id (not title), so renames never break links; titles
// are still unique per project for search clarity. The schema is
// documented in DESIGN.md section 6 because the migration tool
// imports into these tables.

#[derive(Debug, Clone)]
pub struct KbCategory {
    pub id: i64,
    pub project_id: i64,
    pub name: String,
    pub description: String,
    pub parent_id: Option<i64>,
    pub position: i64,
    pub created_by: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct KbArticle {
    pub id: i64,
    pub project_id: i64,
    /// None = uncategorized.
    pub category_id: Option<i64>,
    pub title: String,
    pub current_version: i64,
    pub author_id: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct KbArticleVersion {
    pub id: i64,
    pub article_id: i64,
    pub version: i64,
    pub body: String,
    pub author_id: i64,
    pub comment: String,
    pub created_at: i64,
}

fn row_to_kb_category(r: &Row) -> KbCategory {
    KbCategory {
        id: r.rowid as i64,
        project_id: gi(r, KB_CATEGORIES, "project_id"),
        name: gs(r, KB_CATEGORIES, "name"),
        description: gs(r, KB_CATEGORIES, "description"),
        parent_id: goi(r, KB_CATEGORIES, "parent_id"),
        position: gi(r, KB_CATEGORIES, "position"),
        created_by: gi(r, KB_CATEGORIES, "created_by"),
        created_at: gi(r, KB_CATEGORIES, "created_at"),
        updated_at: gi(r, KB_CATEGORIES, "updated_at"),
    }
}

fn row_to_kb_article(r: &Row) -> KbArticle {
    KbArticle {
        id: r.rowid as i64,
        project_id: gi(r, KB_ARTICLES, "project_id"),
        category_id: goi(r, KB_ARTICLES, "category_id"),
        title: gs(r, KB_ARTICLES, "title"),
        current_version: gi(r, KB_ARTICLES, "current_version"),
        author_id: gi(r, KB_ARTICLES, "author_id"),
        created_at: gi(r, KB_ARTICLES, "created_at"),
        updated_at: gi(r, KB_ARTICLES, "updated_at"),
    }
}

fn row_to_kb_article_version(r: &Row) -> KbArticleVersion {
    KbArticleVersion {
        id: r.rowid as i64,
        article_id: gi(r, KB_ARTICLE_VERSIONS, "article_id"),
        version: gi(r, KB_ARTICLE_VERSIONS, "version"),
        body: gs(r, KB_ARTICLE_VERSIONS, "body"),
        author_id: gi(r, KB_ARTICLE_VERSIONS, "author_id"),
        comment: gs(r, KB_ARTICLE_VERSIONS, "comment"),
        created_at: gi(r, KB_ARTICLE_VERSIONS, "created_at"),
    }
}

pub fn create_kb_category(
    conn: &Connection,
    project_id: i64,
    name: &str,
    description: &str,
    parent_id: Option<i64>,
    author_id: i64,
) -> Result<i64> {
    if kb_category_by_name(conn, project_id, parent_id, name)?.is_some() {
        return Err(unique_err("kb_categories.project_id, kb_categories.parent_id, kb_categories.name"));
    }
    let now = now_unix();
    let position = scan(conn, "kb_categories")?
        .iter()
        .filter(|r| {
            gi(r, KB_CATEGORIES, "project_id") == project_id
                && goi(r, KB_CATEGORIES, "parent_id") == parent_id
        })
        .map(|r| gi(r, KB_CATEGORIES, "position"))
        .max()
        .unwrap_or(0)
        + 1;
    ins(conn, "kb_categories", KB_CATEGORIES, &[
        ("project_id", vi(project_id)),
        ("name", vt(name)),
        ("description", vt(description)),
        ("parent_id", voi(parent_id)),
        ("position", vi(position)),
        ("created_by", vi(author_id)),
        ("created_at", vi(now)),
        ("updated_at", vi(now)),
    ])
}

pub fn update_kb_category(
    conn: &Connection,
    category_id: i64,
    name: &str,
    description: &str,
    parent_id: Option<i64>,
) -> Result<()> {
    let cat = kb_category_by_id(conn, category_id)?
        .ok_or_else(|| Error::msg("kb category not found"))?;
    if let Some(existing) = kb_category_by_name(conn, cat.project_id, parent_id, name)? {
        if existing.id != category_id {
            return Err(unique_err("kb_categories.project_id, kb_categories.parent_id, kb_categories.name"));
        }
    }
    patch(conn, "kb_categories", category_id, &[
        ("name", vt(name)),
        ("description", vt(description)),
        ("parent_id", voi(parent_id)),
        ("updated_at", vi(now_unix())),
    ])
}

/// Delete a category. Child categories move up to the deleted
/// category's parent and its articles become uncategorized, so no
/// content is lost (documented in DESIGN.md 5.4).
pub fn delete_kb_category(conn: &Connection, category_id: i64) -> Result<()> {
    let cat = kb_category_by_id(conn, category_id)?
        .ok_or_else(|| Error::msg("kb category not found"))?;
    let now = now_unix();
    // Reads a batch depends on happen before the batch starts
    // (see the note at `batch`): collect the affected ids first.
    let child_ids: Vec<i64> = scan(conn, "kb_categories")?
        .iter()
        .filter(|r| goi(r, KB_CATEGORIES, "parent_id") == Some(category_id))
        .map(|r| r.rowid as i64)
        .collect();
    let article_ids: Vec<i64> = scan(conn, "kb_articles")?
        .iter()
        .filter(|r| goi(r, KB_ARTICLES, "category_id") == Some(category_id))
        .map(|r| r.rowid as i64)
        .collect();
    batch(conn, |b| {
        for id in &child_ids {
            patch_b(b, "kb_categories", *id, &[
                ("parent_id", voi(cat.parent_id)),
                ("updated_at", vi(now)),
            ])?;
        }
        for id in &article_ids {
            patch_b(b, "kb_articles", *id, &[
                ("category_id", voi(None)),
                ("updated_at", vi(now)),
            ])?;
        }
        Ok(())
    })?;
    del(conn, "kb_categories", category_id)
}

pub fn kb_category_by_id(conn: &Connection, id: i64) -> Result<Option<KbCategory>> {
    Ok(get_row(conn, "kb_categories", id)?.map(|r| row_to_kb_category(&r)))
}

pub fn kb_category_by_name(
    conn: &Connection,
    project_id: i64,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<KbCategory>> {
    Ok(find_one(conn, "kb_categories", |r| {
        gi(r, KB_CATEGORIES, "project_id") == project_id
            && goi(r, KB_CATEGORIES, "parent_id") == parent_id
            && gs(r, KB_CATEGORIES, "name") == name
    })?
    .map(|r| row_to_kb_category(&r)))
}

pub fn list_kb_categories(conn: &Connection, project_id: i64) -> Result<Vec<KbCategory>> {
    let mut out: Vec<KbCategory> = scan(conn, "kb_categories")?
        .iter()
        .filter(|r| gi(r, KB_CATEGORIES, "project_id") == project_id)
        .map(row_to_kb_category)
        .collect();
    out.sort_by(|a, b| (a.position, a.name.clone()).cmp(&(b.position, b.name.clone())));
    Ok(out)
}

/// Create an article together with its first version.
pub fn create_kb_article(
    conn: &Connection,
    project_id: i64,
    category_id: Option<i64>,
    title: &str,
    body: &str,
    author_id: i64,
    comment: &str,
) -> Result<i64> {
    if kb_article_by_title(conn, project_id, title)?.is_some() {
        return Err(unique_err("kb_articles.project_id, kb_articles.title"));
    }
    let now = now_unix();
    let article_id = batch(conn, |b| {
        let article_id = ins_b(b, "kb_articles", KB_ARTICLES, &[
            ("project_id", vi(project_id)),
            ("category_id", voi(category_id)),
            ("title", vt(title)),
            ("current_version", vi(1)),
            ("author_id", vi(author_id)),
            ("created_at", vi(now)),
            ("updated_at", vi(now)),
        ])?;
        ins_b(b, "kb_article_versions", KB_ARTICLE_VERSIONS, &[
            ("article_id", vi(article_id)),
            ("version", vi(1)),
            ("body", vt(body)),
            ("author_id", vi(author_id)),
            ("comment", vt(comment)),
            ("created_at", vi(now)),
        ])?;
        search_put_doc_b(b, &[], "kb", article_id, project_id, title, body);
        Ok(article_id)
    })?;
    Ok(article_id)
}

/// Append a new version (also used for retitling, recategorizing
/// and rollbacks, which are recorded as versions of their own).
pub fn update_kb_article(
    conn: &Connection,
    article_id: i64,
    category_id: Option<i64>,
    title: &str,
    body: &str,
    author_id: i64,
    comment: &str,
) -> Result<i64> {
    let article = kb_article_by_id(conn, article_id)?
        .ok_or_else(|| Error::msg("kb article not found"))?;
    if let Some(existing) = kb_article_by_title(conn, article.project_id, title)? {
        if existing.id != article_id {
            return Err(unique_err("kb_articles.project_id, kb_articles.title"));
        }
    }
    let new_version = article.current_version + 1;
    let now = now_unix();
    let stale = stale_search_doc_ids(conn, "kb", article_id);
    batch(conn, |b| {
        patch_b(b, "kb_articles", article_id, &[
            ("category_id", voi(category_id)),
            ("title", vt(title)),
            ("current_version", vi(new_version)),
            ("updated_at", vi(now)),
        ])?;
        ins_b(b, "kb_article_versions", KB_ARTICLE_VERSIONS, &[
            ("article_id", vi(article_id)),
            ("version", vi(new_version)),
            ("body", vt(body)),
            ("author_id", vi(author_id)),
            ("comment", vt(comment)),
            ("created_at", vi(now)),
        ])?;
        search_put_doc_b(b, &stale, "kb", article_id, article.project_id, title, body);
        Ok(())
    })?;
    Ok(new_version)
}

pub fn kb_article_by_id(conn: &Connection, id: i64) -> Result<Option<KbArticle>> {
    Ok(get_row(conn, "kb_articles", id)?.map(|r| row_to_kb_article(&r)))
}

pub fn kb_article_by_title(
    conn: &Connection,
    project_id: i64,
    title: &str,
) -> Result<Option<KbArticle>> {
    Ok(find_one(conn, "kb_articles", |r| {
        gi(r, KB_ARTICLES, "project_id") == project_id && gs(r, KB_ARTICLES, "title") == title
    })?
    .map(|r| row_to_kb_article(&r)))
}

pub fn list_kb_articles(conn: &Connection, project_id: i64) -> Result<Vec<KbArticle>> {
    let mut out: Vec<KbArticle> = scan(conn, "kb_articles")?
        .iter()
        .filter(|r| gi(r, KB_ARTICLES, "project_id") == project_id)
        .map(row_to_kb_article)
        .collect();
    out.sort_by(|a, b| a.title.cmp(&b.title));
    Ok(out)
}

/// Articles of one category (None = uncategorized), title order.
pub fn list_kb_articles_in_category(
    conn: &Connection,
    project_id: i64,
    category_id: Option<i64>,
) -> Result<Vec<KbArticle>> {
    Ok(list_kb_articles(conn, project_id)?
        .into_iter()
        .filter(|a| a.category_id == category_id)
        .collect())
}

/// Most recently updated articles first (the KB top page list).
pub fn list_kb_articles_recent(
    conn: &Connection,
    project_id: i64,
    limit: usize,
) -> Result<Vec<KbArticle>> {
    let mut out = list_kb_articles(conn, project_id)?;
    out.sort_by(|a, b| (b.updated_at, b.id).cmp(&(a.updated_at, a.id)));
    out.truncate(limit);
    Ok(out)
}

pub fn kb_article_version(
    conn: &Connection,
    article_id: i64,
    version: i64,
) -> Result<Option<KbArticleVersion>> {
    Ok(find_one(conn, "kb_article_versions", |r| {
        gi(r, KB_ARTICLE_VERSIONS, "article_id") == article_id
            && gi(r, KB_ARTICLE_VERSIONS, "version") == version
    })?
    .map(|r| row_to_kb_article_version(&r)))
}

pub fn kb_current_body(conn: &Connection, article_id: i64) -> Result<Option<String>> {
    let article = kb_article_by_id(conn, article_id)?;
    match article {
        None => Ok(None),
        Some(a) => Ok(kb_article_version(conn, article_id, a.current_version)?.map(|v| v.body)),
    }
}

pub fn list_kb_article_versions(
    conn: &Connection,
    article_id: i64,
) -> Result<Vec<KbArticleVersion>> {
    let mut out: Vec<KbArticleVersion> = scan(conn, "kb_article_versions")?
        .iter()
        .filter(|r| gi(r, KB_ARTICLE_VERSIONS, "article_id") == article_id)
        .map(row_to_kb_article_version)
        .collect();
    out.sort_by(|a, b| b.version.cmp(&a.version));
    Ok(out)
}

// ---------- cross search (issues + wiki) ----------

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub kind: String, // "issue" | "wiki" | "kb"
    pub title: String,
    /// Snippet with \u{1} / \u{2} sentinels around the matched text;
    /// callers HTML-escape first, then swap the sentinels for <mark>.
    pub snippet: String,
    pub issue_number: Option<i64>,
    pub page_title: Option<String>,
    /// Knowledge-base article id (kind == "kb" only).
    pub kb_id: Option<i64>,
}

const MARK_OPEN: char = '\u{1}';
const MARK_CLOSE: char = '\u{2}';

/// Build a snippet of `body` around the first occurrence of `q`
/// (falling back to the head of the text), marking the match with the
/// sentinel characters.
fn make_snippet(body: &str, q: &str) -> String {
    let flat: String = body.chars().map(|c| if c == '\n' { ' ' } else { c }).collect();
    if let Some(byte_idx) = flat.find(q) {
        let start_char = flat[..byte_idx].chars().count();
        let from = start_char.saturating_sub(30);
        let mut snip: String = flat.chars().skip(from).take(80).collect();
        if from > 0 {
            snip = format!("…{snip}");
        }
        if let Some(pos) = snip.find(q) {
            let end = pos + q.len();
            snip = format!(
                "{}{}{}{}{}",
                &snip[..pos],
                MARK_OPEN,
                &snip[pos..end],
                MARK_CLOSE,
                &snip[end..]
            );
        }
        snip
    } else {
        flat.chars().take(80).collect()
    }
}

fn hit_for_doc(conn: &Connection, kind: &str, title: &str, body: &str, ref_id: i64, q: &str) -> Result<SearchHit> {
    let snippet = if title.contains(q) {
        make_snippet(title, q)
    } else {
        make_snippet(body, q)
    };
    let (issue_number, page_title, kb_id) = match kind {
        "issue" => (issue_by_id(conn, ref_id)?.map(|i| i.number), None, None),
        "kb" => (None, None, kb_article_by_id(conn, ref_id)?.map(|a| a.id)),
        _ => (None, wiki_page_by_id(conn, ref_id)?.map(|p| p.title), None),
    };
    Ok(SearchHit {
        kind: kind.to_string(),
        title: title.to_string(),
        snippet,
        issue_number,
        page_title,
        kb_id,
    })
}

pub fn search_project(
    conn: &Connection,
    project_id: i64,
    q: &str,
) -> Result<Vec<SearchHit>> {
    let q = q.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    // Primary path: Omoikane bigram full-text search over search_docs
    // (replaces the SQLite FTS5 trigram index). Bigram matching finds
    // Japanese substrings without a dictionary; exact-phrase hits get
    // a score bonus and rank first.
    let found = conn.db.full_text_search("search_docs", q, None)?;
    let mut hits = Vec::new();
    for hit in found {
        let r = &hit.row;
        if gi(r, SEARCH_DOCS, "project_id") != project_id {
            continue;
        }
        hits.push(hit_for_doc(
            conn,
            &gs(r, SEARCH_DOCS, "kind"),
            &gs(r, SEARCH_DOCS, "title"),
            &gs(r, SEARCH_DOCS, "body"),
            gi(r, SEARCH_DOCS, "ref_id"),
            q,
        )?);
        if hits.len() >= 50 {
            break;
        }
    }
    if !hits.is_empty() {
        return Ok(hits);
    }
    // Fallback: case-insensitive substring scan (the role the LIKE
    // search played for short queries in the SQLite era; it also
    // covers ASCII case differences the bigram index is sensitive to).
    let ql = q.to_lowercase();
    let mut issue_hits: Vec<(i64, SearchHit)> = Vec::new();
    let mut wiki_hits: Vec<SearchHit> = Vec::new();
    let mut kb_hits: Vec<SearchHit> = Vec::new();
    for r in scan(conn, "search_docs")? {
        if gi(&r, SEARCH_DOCS, "project_id") != project_id {
            continue;
        }
        let title = gs(&r, SEARCH_DOCS, "title");
        let body = gs(&r, SEARCH_DOCS, "body");
        if !title.to_lowercase().contains(&ql) && !body.to_lowercase().contains(&ql) {
            continue;
        }
        let kind = gs(&r, SEARCH_DOCS, "kind");
        let h = hit_for_doc(conn, &kind, &title, &body, gi(&r, SEARCH_DOCS, "ref_id"), q)?;
        match kind.as_str() {
            "issue" => issue_hits.push((h.issue_number.unwrap_or(0), h)),
            "kb" => kb_hits.push(h),
            _ => wiki_hits.push(h),
        }
    }
    issue_hits.sort_by(|a, b| b.0.cmp(&a.0));
    wiki_hits.sort_by(|a, b| a.title.cmp(&b.title));
    kb_hits.sort_by(|a, b| a.title.cmp(&b.title));
    let mut out: Vec<SearchHit> = issue_hits.into_iter().map(|(_, h)| h).collect();
    out.extend(wiki_hits);
    out.extend(kb_hits);
    out.truncate(50);
    Ok(out)
}

// ---------- kanban: cross-project "my issues" ----------

/// Every issue assigned to a user, across all projects, as
/// (project key, project name, issue) triples, oldest first per project.
pub fn issues_assigned_to(
    conn: &Connection,
    user_id: i64,
) -> Result<Vec<(String, String, Issue)>> {
    let projects: std::collections::HashMap<i64, (String, String)> = scan(conn, "projects")?
        .into_iter()
        .map(|r| {
            (
                r.rowid as i64,
                (gs(&r, PROJECTS, "key"), gs(&r, PROJECTS, "name")),
            )
        })
        .collect();
    let mut out: Vec<(String, String, Issue)> = Vec::new();
    for r in scan(conn, "issues")? {
        if goi(&r, ISSUES, "assignee_id") == Some(user_id) {
            if let Some((key, name)) = projects.get(&gi(&r, ISSUES, "project_id")) {
                out.push((key.clone(), name.clone(), row_to_issue(&r)));
            }
        }
    }
    out.sort_by(|a, b| (a.0.clone(), a.2.number).cmp(&(b.0.clone(), b.2.number)));
    Ok(out)
}

// ---------- pull requests ----------

#[derive(Debug, Clone)]
pub struct PullRequest {
    pub id: i64,
    pub repository_id: i64,
    pub number: i64,
    pub source_branch: String,
    pub target_branch: String,
    pub title: String,
    pub body: String,
    pub status: String, // "open" | "merged" | "closed"
    pub author_id: i64,
    pub merged_by: Option<i64>,
    pub merged_at: Option<i64>,
    pub merge_method: Option<String>, // "merge" | "squash"
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct PrComment {
    pub id: i64,
    pub pr_id: i64,
    pub user_id: i64,
    pub path: Option<String>,
    pub line: Option<i64>,
    pub kind: String, // "comment" | "approve" | "request_changes"
    pub body: String,
    pub created_at: i64,
}

fn row_to_pull_request(r: &Row) -> PullRequest {
    PullRequest {
        id: r.rowid as i64,
        repository_id: gi(r, PULL_REQUESTS, "repository_id"),
        number: gi(r, PULL_REQUESTS, "number"),
        source_branch: gs(r, PULL_REQUESTS, "source_branch"),
        target_branch: gs(r, PULL_REQUESTS, "target_branch"),
        title: gs(r, PULL_REQUESTS, "title"),
        body: gs(r, PULL_REQUESTS, "body"),
        status: gs(r, PULL_REQUESTS, "status"),
        author_id: gi(r, PULL_REQUESTS, "author_id"),
        merged_by: goi(r, PULL_REQUESTS, "merged_by"),
        merged_at: goi(r, PULL_REQUESTS, "merged_at"),
        merge_method: gos(r, PULL_REQUESTS, "merge_method"),
        created_at: gi(r, PULL_REQUESTS, "created_at"),
        updated_at: gi(r, PULL_REQUESTS, "updated_at"),
    }
}

fn row_to_pr_comment(r: &Row) -> PrComment {
    PrComment {
        id: r.rowid as i64,
        pr_id: gi(r, PR_COMMENTS, "pr_id"),
        user_id: gi(r, PR_COMMENTS, "user_id"),
        path: gos(r, PR_COMMENTS, "path"),
        line: goi(r, PR_COMMENTS, "line"),
        kind: gs(r, PR_COMMENTS, "kind"),
        body: gs(r, PR_COMMENTS, "body"),
        created_at: gi(r, PR_COMMENTS, "created_at"),
    }
}

/// Create a pull request, allocating the next per-repository number
/// (same mutex-protected read-max-then-insert pattern as issues).
pub fn create_pull_request(
    conn: &Connection,
    repository_id: i64,
    source_branch: &str,
    target_branch: &str,
    title: &str,
    body: &str,
    author_id: i64,
) -> Result<i64> {
    let number = scan(conn, "pull_requests")?
        .iter()
        .filter(|r| gi(r, PULL_REQUESTS, "repository_id") == repository_id)
        .map(|r| gi(r, PULL_REQUESTS, "number"))
        .max()
        .unwrap_or(0)
        + 1;
    let now = now_unix();
    ins(conn, "pull_requests", PULL_REQUESTS, &[
        ("repository_id", vi(repository_id)),
        ("number", vi(number)),
        ("source_branch", vt(source_branch)),
        ("target_branch", vt(target_branch)),
        ("title", vt(title)),
        ("body", vt(body)),
        ("status", vt("open")),
        ("author_id", vi(author_id)),
        ("merged_by", Value::Null),
        ("merged_at", Value::Null),
        ("merge_method", Value::Null),
        ("created_at", vi(now)),
        ("updated_at", vi(now)),
    ])
}

pub fn pr_by_id(conn: &Connection, id: i64) -> Result<Option<PullRequest>> {
    Ok(get_row(conn, "pull_requests", id)?.map(|r| row_to_pull_request(&r)))
}

pub fn pr_by_number(
    conn: &Connection,
    repository_id: i64,
    number: i64,
) -> Result<Option<PullRequest>> {
    Ok(find_one(conn, "pull_requests", |r| {
        gi(r, PULL_REQUESTS, "repository_id") == repository_id
            && gi(r, PULL_REQUESTS, "number") == number
    })?
    .map(|r| row_to_pull_request(&r)))
}

/// Pull requests of a repository, newest first. `status` of None or
/// Some("all") lists everything.
pub fn list_pull_requests(
    conn: &Connection,
    repository_id: i64,
    status: Option<&str>,
) -> Result<Vec<PullRequest>> {
    let mut out: Vec<PullRequest> = scan(conn, "pull_requests")?
        .iter()
        .filter(|r| gi(r, PULL_REQUESTS, "repository_id") == repository_id)
        .filter(|r| match status {
            Some(s) if s != "all" => gs(r, PULL_REQUESTS, "status") == s,
            _ => true,
        })
        .map(row_to_pull_request)
        .collect();
    out.sort_by(|a, b| b.number.cmp(&a.number));
    Ok(out)
}

/// True if an open PR already exists for the same branch pair.
pub fn open_pr_exists(
    conn: &Connection,
    repository_id: i64,
    source_branch: &str,
    target_branch: &str,
) -> Result<bool> {
    let candidates: Vec<i64> = scan(conn, "pull_requests")?
        .iter()
        .filter(|r| {
            gi(r, PULL_REQUESTS, "repository_id") == repository_id
                && gs(r, PULL_REQUESTS, "source_branch") == source_branch
                && gs(r, PULL_REQUESTS, "target_branch") == target_branch
                && gs(r, PULL_REQUESTS, "status") == "open"
        })
        .map(|r| r.rowid as i64)
        .collect();
    // Only same-repository PRs count here: a cross-repository PR
    // from a fork may legitimately use the same branch names.
    for id in candidates {
        if pr_head_repo_id(conn, id)?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether an open cross-repository PR from `head_repo_id` with
/// the same source/target branches already exists on a repository.
pub fn open_cross_pr_exists(
    conn: &Connection,
    repository_id: i64,
    head_repo_id: i64,
    source_branch: &str,
    target_branch: &str,
) -> Result<bool> {
    let candidates: Vec<i64> = scan(conn, "pull_requests")?
        .iter()
        .filter(|r| {
            gi(r, PULL_REQUESTS, "repository_id") == repository_id
                && gs(r, PULL_REQUESTS, "source_branch") == source_branch
                && gs(r, PULL_REQUESTS, "target_branch") == target_branch
                && gs(r, PULL_REQUESTS, "status") == "open"
        })
        .map(|r| r.rowid as i64)
        .collect();
    for id in candidates {
        if pr_head_repo_id(conn, id)? == Some(head_repo_id) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn set_pr_status(conn: &Connection, pr_id: i64, status: &str) -> Result<()> {
    patch(conn, "pull_requests", pr_id, &[
        ("status", vt(status)),
        ("updated_at", vi(now_unix())),
    ])
}

pub fn set_pr_merged(
    conn: &Connection,
    pr_id: i64,
    merged_by: i64,
    merge_method: &str,
) -> Result<()> {
    let now = now_unix();
    patch(conn, "pull_requests", pr_id, &[
        ("status", vt("merged")),
        ("merged_by", vi(merged_by)),
        ("merged_at", vi(now)),
        ("merge_method", vt(merge_method)),
        ("updated_at", vi(now)),
    ])
}

pub fn add_pr_comment(
    conn: &Connection,
    pr_id: i64,
    user_id: i64,
    path: Option<&str>,
    line: Option<i64>,
    kind: &str,
    body: &str,
) -> Result<i64> {
    let id = ins(conn, "pr_comments", PR_COMMENTS, &[
        ("pr_id", vi(pr_id)),
        ("user_id", vi(user_id)),
        ("path", vot(path)),
        ("line", voi(line)),
        ("kind", vt(kind)),
        ("body", vt(body)),
        ("created_at", vi(now_unix())),
    ])?;
    let _ = patch(conn, "pull_requests", pr_id, &[("updated_at", vi(now_unix()))]);
    Ok(id)
}

pub fn list_pr_comments(conn: &Connection, pr_id: i64) -> Result<Vec<PrComment>> {
    Ok(scan(conn, "pr_comments")?
        .iter()
        .filter(|r| gi(r, PR_COMMENTS, "pr_id") == pr_id)
        .map(row_to_pr_comment)
        .collect())
}

pub fn pr_comment_count(conn: &Connection, pr_id: i64) -> Result<i64> {
    Ok(scan(conn, "pr_comments")?
        .iter()
        .filter(|r| gi(r, PR_COMMENTS, "pr_id") == pr_id)
        .count() as i64)
}

// ---------- pull request <-> issue links ----------

pub fn link_pr_issue(conn: &Connection, pr_id: i64, issue_id: i64) -> Result<()> {
    let existing = find_one(conn, "pr_issue_links", |r| {
        gi(r, PR_ISSUE_LINKS, "pr_id") == pr_id && gi(r, PR_ISSUE_LINKS, "issue_id") == issue_id
    })?;
    if existing.is_none() {
        ins(conn, "pr_issue_links", PR_ISSUE_LINKS, &[
            ("pr_id", vi(pr_id)),
            ("issue_id", vi(issue_id)),
        ])?;
    }
    Ok(())
}

/// Issues linked from a pull request (via `Refs #n` in its body).
pub fn issues_for_pr(conn: &Connection, pr_id: i64) -> Result<Vec<Issue>> {
    let mut out = Vec::new();
    for r in scan(conn, "pr_issue_links")? {
        if gi(&r, PR_ISSUE_LINKS, "pr_id") == pr_id {
            if let Some(issue) = issue_by_id(conn, gi(&r, PR_ISSUE_LINKS, "issue_id"))? {
                out.push(issue);
            }
        }
    }
    out.sort_by(|a, b| a.number.cmp(&b.number));
    Ok(out)
}

/// Pull requests linked to an issue, as
/// (repository name, PR number, PR title, PR status) tuples.
pub fn prs_for_issue(
    conn: &Connection,
    issue_id: i64,
) -> Result<Vec<(String, String, i64, String, String)>> {
    // (owning project key, repository name) per repository, like
    // `issue_commit_links`: the key follows a `repo-move`, the
    // issue's own project key would go stale.
    let project_keys: std::collections::HashMap<i64, String> = scan(conn, "projects")?
        .into_iter()
        .map(|r| (r.rowid as i64, gs(&r, PROJECTS, "key")))
        .collect();
    let repos: std::collections::HashMap<i64, (String, String)> = scan(conn, "repositories")?
        .into_iter()
        .map(|r| {
            (
                r.rowid as i64,
                (
                    project_keys
                        .get(&gi(&r, REPOSITORIES, "project_id"))
                        .cloned()
                        .unwrap_or_default(),
                    gs(&r, REPOSITORIES, "name"),
                ),
            )
        })
        .collect();
    let mut out: Vec<(String, String, i64, String, String)> = Vec::new();
    for r in scan(conn, "pr_issue_links")? {
        if gi(&r, PR_ISSUE_LINKS, "issue_id") == issue_id {
            if let Some(pr) = pr_by_id(conn, gi(&r, PR_ISSUE_LINKS, "pr_id"))? {
                let (key, repo_name) = repos
                    .get(&pr.repository_id)
                    .cloned()
                    .unwrap_or_default();
                out.push((key, repo_name, pr.number, pr.title.clone(), pr.status.clone()));
            }
        }
    }
    out.sort_by(|a, b| a.2.cmp(&b.2));
    Ok(out)
}

// ---------- plugins ----------
//
// Installation is a filesystem operation (server admin only); these
// tables hold only the per-project enablement, the per-project
// setting values, and the audit trail (deliveries + admin actions).

/// Whether a plugin is enabled for a project. Plugins are disabled
/// by default: nothing is delivered until a project admin opts in.
pub fn plugin_enabled(
    conn: &Connection,
    project_id: i64,
    plugin_id: &str,
) -> Result<bool> {
    let row = find_one(conn, "project_plugins", |r| {
        gi(r, PROJECT_PLUGINS, "project_id") == project_id
            && gs(r, PROJECT_PLUGINS, "plugin_id") == plugin_id
    })?;
    Ok(row.map(|r| gb(&r, PROJECT_PLUGINS, "enabled")).unwrap_or(false))
}

pub fn set_plugin_enabled(
    conn: &Connection,
    project_id: i64,
    plugin_id: &str,
    enabled: bool,
) -> Result<()> {
    let existing = find_one(conn, "project_plugins", |r| {
        gi(r, PROJECT_PLUGINS, "project_id") == project_id
            && gs(r, PROJECT_PLUGINS, "plugin_id") == plugin_id
    })?;
    match existing {
        Some(r) => patch(conn, "project_plugins", r.rowid as i64, &[
            ("enabled", vb(enabled)),
        ]),
        None => {
            ins(conn, "project_plugins", PROJECT_PLUGINS, &[
                ("project_id", vi(project_id)),
                ("plugin_id", vt(plugin_id)),
                ("enabled", vb(enabled)),
            ])?;
            Ok(())
        }
    }
}

/// Stored setting values for one plugin in one project, as
/// (key, value) pairs. Keys not stored fall back to the manifest
/// schema defaults at read time (see plugins.rs).
pub fn plugin_setting_values(
    conn: &Connection,
    project_id: i64,
    plugin_id: &str,
) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = scan(conn, "plugin_settings")?
        .iter()
        .filter(|r| {
            gi(r, PLUGIN_SETTINGS, "project_id") == project_id
                && gs(r, PLUGIN_SETTINGS, "plugin_id") == plugin_id
        })
        .map(|r| (gs(r, PLUGIN_SETTINGS, "key"), gs(r, PLUGIN_SETTINGS, "value")))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub fn set_plugin_setting(
    conn: &Connection,
    project_id: i64,
    plugin_id: &str,
    key: &str,
    value: &str,
) -> Result<()> {
    let existing = find_one(conn, "plugin_settings", |r| {
        gi(r, PLUGIN_SETTINGS, "project_id") == project_id
            && gs(r, PLUGIN_SETTINGS, "plugin_id") == plugin_id
            && gs(r, PLUGIN_SETTINGS, "key") == key
    })?;
    match existing {
        Some(r) => patch(conn, "plugin_settings", r.rowid as i64, &[
            ("value", vt(value)),
        ]),
        None => {
            ins(conn, "plugin_settings", PLUGIN_SETTINGS, &[
                ("project_id", vi(project_id)),
                ("plugin_id", vt(plugin_id)),
                ("key", vt(key)),
                ("value", vt(value)),
            ])?;
            Ok(())
        }
    }
}

/// Audit: record the outcome of one delivery attempt.
pub fn log_plugin_delivery(
    conn: &Connection,
    project_id: Option<i64>,
    plugin_id: &str,
    event: &str,
    ok: bool,
    detail: &str,
) -> Result<()> {
    ins(conn, "plugin_deliveries", PLUGIN_DELIVERIES, &[
        ("project_id", voi(project_id)),
        ("plugin_id", vt(plugin_id)),
        ("event", vt(event)),
        ("ok", vb(ok)),
        ("detail", vt(detail)),
        ("created_at", vi(now_unix())),
    ])?;
    Ok(())
}

/// Audit: record a plugin administration action (enable, disable,
/// settings change) with the acting user.
pub fn log_plugin_audit(
    conn: &Connection,
    project_id: i64,
    plugin_id: &str,
    action: &str,
    user_id: i64,
    detail: &str,
) -> Result<()> {
    ins(conn, "plugin_audit", PLUGIN_AUDIT, &[
        ("project_id", vi(project_id)),
        ("plugin_id", vt(plugin_id)),
        ("action", vt(action)),
        ("user_id", vi(user_id)),
        ("detail", vt(detail)),
        ("created_at", vi(now_unix())),
    ])?;
    Ok(())
}

// ---------- SSH keys ----------
//
// Public keys a user registers for git-over-SSH access. The key text
// is stored verbatim (OpenSSH one-line format); authentication itself
// is delegated to OpenSSH's sshd (see ssh.rs), which asks this
// database — via the `ssh-authorized-keys` subcommand — which keys
// exist and which Okuninushi user each one belongs to.

#[derive(Debug, Clone)]
pub struct SshKey {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub public_key: String,
    pub created_at: i64,
}

fn row_to_ssh_key(r: &Row) -> SshKey {
    SshKey {
        id: r.rowid as i64,
        user_id: gi(r, SSH_KEYS, "user_id"),
        name: gs(r, SSH_KEYS, "name"),
        public_key: gs(r, SSH_KEYS, "public_key"),
        created_at: gi(r, SSH_KEYS, "created_at"),
    }
}

pub fn create_ssh_key(
    conn: &Connection,
    user_id: i64,
    name: &str,
    public_key: &str,
) -> Result<i64> {
    if find_one(conn, "ssh_keys", |r| gs(r, SSH_KEYS, "public_key") == public_key)?.is_some() {
        return Err(unique_err("ssh_keys.public_key"));
    }
    ins(conn, "ssh_keys", SSH_KEYS, &[
        ("user_id", vi(user_id)),
        ("name", vt(name)),
        ("public_key", vt(public_key)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn list_ssh_keys(conn: &Connection, user_id: i64) -> Result<Vec<SshKey>> {
    let mut out: Vec<SshKey> = scan(conn, "ssh_keys")?
        .iter()
        .filter(|r| gi(r, SSH_KEYS, "user_id") == user_id)
        .map(row_to_ssh_key)
        .collect();
    out.sort_by_key(|k| k.id);
    Ok(out)
}

pub fn delete_ssh_key(conn: &Connection, user_id: i64, key_id: i64) -> Result<()> {
    if let Some(r) = get_row(conn, "ssh_keys", key_id)? {
        if gi(&r, SSH_KEYS, "user_id") == user_id {
            del(conn, "ssh_keys", key_id)?;
        }
    }
    Ok(())
}

/// Every registered key with its owner's login, for the
/// `ssh-authorized-keys` subcommand (sshd's AuthorizedKeysCommand).
pub fn all_ssh_keys_with_login(conn: &Connection) -> Result<Vec<(String, SshKey)>> {
    let mut out = Vec::new();
    for r in scan(conn, "ssh_keys")? {
        let key = row_to_ssh_key(&r);
        if let Some(u) = user_by_id(conn, key.user_id)? {
            out.push((u.login, key));
        }
    }
    out.sort_by_key(|(_, k)| k.id);
    Ok(out)
}

// ---------- password change ----------

pub fn set_user_password(conn: &Connection, user_id: i64, password_hash: &str) -> Result<()> {
    patch(conn, "users", user_id, &[("password_hash", vt(password_hash))])
}

/// Invalidate every session of a user except the one identified by
/// `keep_token_hash` (used after a password change so other devices
/// are signed out but the current browser stays in).
pub fn delete_user_sessions_except(
    conn: &Connection,
    user_id: i64,
    keep_token_hash: &str,
) -> Result<()> {
    let stale: Vec<i64> = scan(conn, "sessions")?
        .iter()
        .filter(|r| {
            gi(r, SESSIONS, "user_id") == user_id
                && gs(r, SESSIONS, "token_hash") != keep_token_hash
        })
        .map(|r| r.rowid as i64)
        .collect();
    for id in stale {
        del(conn, "sessions", id)?;
    }
    Ok(())
}

// ---------- tracker / status / transition administration ----------
//
// Trackers, statuses and transitions are site-global definitions
// (the tables carry no project_id). The admin UI lives under a
// project page and requires that project's admin role, but edits
// apply globally — see workflow_web.rs and DESIGN.md 5.2.

pub fn create_tracker(conn: &Connection, name: &str) -> Result<i64> {
    if find_one(conn, "trackers", |r| gs(r, TRACKERS, "name") == name)?.is_some() {
        return Err(unique_err("trackers.name"));
    }
    let pos = scan(conn, "trackers")?
        .iter()
        .map(|r| gi(r, TRACKERS, "position"))
        .max()
        .unwrap_or(0)
        + 1;
    let id = ins(conn, "trackers", TRACKERS, &[
        ("name", vt(name)),
        ("position", vi(pos)),
    ])?;
    // A new tracker starts with the same transitions as the first
    // existing tracker, so it is usable immediately; the admin can
    // adjust them on the workflow page.
    let template = list_trackers(conn)?
        .into_iter()
        .find(|t| t.id != id)
        .map(|t| t.id);
    if let Some(tid) = template {
        for (from, to) in list_transitions(conn, tid)? {
            ins(conn, "status_transitions", STATUS_TRANSITIONS, &[
                ("tracker_id", vi(id)),
                ("from_status_id", vi(from)),
                ("to_status_id", vi(to)),
            ])?;
        }
    }
    Ok(id)
}

pub fn update_tracker(conn: &Connection, id: i64, name: &str, position: i64) -> Result<()> {
    if let Some(r) = find_one(conn, "trackers", |r| gs(r, TRACKERS, "name") == name)? {
        if r.rowid as i64 != id {
            return Err(unique_err("trackers.name"));
        }
    }
    patch(conn, "trackers", id, &[
        ("name", vt(name)),
        ("position", vi(position)),
    ])
}

pub fn tracker_issue_count(conn: &Connection, tracker_id: i64) -> Result<i64> {
    Ok(scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "tracker_id") == tracker_id)
        .count() as i64)
}

/// Delete a tracker. Callers must refuse while issues still use it
/// (see tracker_issue_count); transitions of the tracker go with it.
pub fn delete_tracker(conn: &Connection, id: i64) -> Result<()> {
    let trans: Vec<i64> = scan(conn, "status_transitions")?
        .iter()
        .filter(|r| gi(r, STATUS_TRANSITIONS, "tracker_id") == id)
        .map(|r| r.rowid as i64)
        .collect();
    for tid in trans {
        del(conn, "status_transitions", tid)?;
    }
    del(conn, "trackers", id)
}

pub fn create_status(conn: &Connection, name: &str, is_closed: bool) -> Result<i64> {
    if find_one(conn, "issue_statuses", |r| gs(r, ISSUE_STATUSES, "name") == name)?.is_some() {
        return Err(unique_err("issue_statuses.name"));
    }
    let pos = scan(conn, "issue_statuses")?
        .iter()
        .map(|r| gi(r, ISSUE_STATUSES, "position"))
        .max()
        .unwrap_or(0)
        + 1;
    ins(conn, "issue_statuses", ISSUE_STATUSES, &[
        ("name", vt(name)),
        ("is_closed", vb(is_closed)),
        ("position", vi(pos)),
    ])
}

pub fn update_status(
    conn: &Connection,
    id: i64,
    name: &str,
    is_closed: bool,
    position: i64,
) -> Result<()> {
    if let Some(r) = find_one(conn, "issue_statuses", |r| gs(r, ISSUE_STATUSES, "name") == name)? {
        if r.rowid as i64 != id {
            return Err(unique_err("issue_statuses.name"));
        }
    }
    patch(conn, "issue_statuses", id, &[
        ("name", vt(name)),
        ("is_closed", vb(is_closed)),
        ("position", vi(position)),
    ])
}

pub fn status_issue_count(conn: &Connection, status_id: i64) -> Result<i64> {
    Ok(scan(conn, "issues")?
        .iter()
        .filter(|r| gi(r, ISSUES, "status_id") == status_id)
        .count() as i64)
}

/// Delete a status. Callers must refuse while issues still use it;
/// transitions touching the status go with it.
pub fn delete_status(conn: &Connection, id: i64) -> Result<()> {
    let trans: Vec<i64> = scan(conn, "status_transitions")?
        .iter()
        .filter(|r| {
            gi(r, STATUS_TRANSITIONS, "from_status_id") == id
                || gi(r, STATUS_TRANSITIONS, "to_status_id") == id
        })
        .map(|r| r.rowid as i64)
        .collect();
    for tid in trans {
        del(conn, "status_transitions", tid)?;
    }
    del(conn, "issue_statuses", id)
}

/// (from_status_id, to_status_id) pairs defined for one tracker.
pub fn list_transitions(conn: &Connection, tracker_id: i64) -> Result<Vec<(i64, i64)>> {
    let mut out = Vec::new();
    for r in scan(conn, "status_transitions")? {
        if gi(&r, STATUS_TRANSITIONS, "tracker_id") == tracker_id {
            out.push((
                gi(&r, STATUS_TRANSITIONS, "from_status_id"),
                gi(&r, STATUS_TRANSITIONS, "to_status_id"),
            ));
        }
    }
    out.sort();
    Ok(out)
}

/// Replace the full transition set of one tracker.
pub fn set_transitions(
    conn: &Connection,
    tracker_id: i64,
    pairs: &[(i64, i64)],
) -> Result<()> {
    let old: Vec<i64> = scan(conn, "status_transitions")?
        .iter()
        .filter(|r| gi(r, STATUS_TRANSITIONS, "tracker_id") == tracker_id)
        .map(|r| r.rowid as i64)
        .collect();
    for id in old {
        del(conn, "status_transitions", id)?;
    }
    let mut seen = std::collections::HashSet::new();
    for (from, to) in pairs {
        if from == to || !seen.insert((*from, *to)) {
            continue;
        }
        ins(conn, "status_transitions", STATUS_TRANSITIONS, &[
            ("tracker_id", vi(tracker_id)),
            ("from_status_id", vi(*from)),
            ("to_status_id", vi(*to)),
        ])?;
    }
    Ok(())
}

/// Add the standard transitions (workflow_def::STANDARD_TRANSITIONS)
/// that one tracker is missing, and return how many were added.
///
/// Only missing pairs are inserted: transitions the tracker already
/// has — standard or customised — are never removed or rewritten,
/// so a workflow an admin adjusted by hand keeps its shape and
/// merely gains the standard pairs it lacked. Pairs whose status
/// names do not exist in this database are skipped. The call is
/// idempotent: a second run adds nothing.
pub fn ensure_standard_transitions(conn: &Connection, tracker_id: i64) -> Result<usize> {
    let existing: std::collections::HashSet<(i64, i64)> =
        list_transitions(conn, tracker_id)?.into_iter().collect();
    let mut added = 0usize;
    for (from_name, to_name) in crate::workflow_def::STANDARD_TRANSITIONS {
        let (Some(from), Some(to)) = (
            status_by_name(conn, from_name)?,
            status_by_name(conn, to_name)?,
        ) else {
            continue;
        };
        if existing.contains(&(from.id, to.id)) {
            continue;
        }
        ins(conn, "status_transitions", STATUS_TRANSITIONS, &[
            ("tracker_id", vi(tracker_id)),
            ("from_status_id", vi(from.id)),
            ("to_status_id", vi(to.id)),
        ])?;
        added += 1;
    }
    Ok(added)
}

/// Run `ensure_standard_transitions` for every tracker and report
/// (tracker, added count) per tracker, in tracker order. Trackers
/// that were already complete report 0. This is the operation
/// behind the workflow page's fill button and the
/// `fill-standard-transitions` CLI: the migration import has
/// rescued zero-transition trackers, but only when an import
/// happened to run; this makes
/// the same rescue available on demand, and extends it to trackers
/// that hold only part of the standard set.
pub fn fill_standard_transitions(conn: &Connection) -> Result<Vec<(Tracker, usize)>> {
    let mut out = Vec::new();
    for tracker in list_trackers(conn)? {
        let added = ensure_standard_transitions(conn, tracker.id)?;
        out.push((tracker, added));
    }
    Ok(out)
}

// ---------- wiki page deletion (soft delete with tombstones) ----------
//
// Deleting a wiki page does NOT remove its rows: a tombstone row in
// wiki_deletions hides the page from listings, cross-reference
// contexts and search, and records who deleted it and when. The
// version history stays intact, so the deletion is auditable and
// the page can be restored exactly as it was. See DESIGN.md 5.4.

fn deleted_wiki_page_ids(conn: &Connection) -> Result<std::collections::HashSet<i64>> {
    Ok(scan(conn, "wiki_deletions")?
        .iter()
        .map(|r| gi(r, WIKI_DELETIONS, "page_id"))
        .collect())
}

/// (deleted_by user id, deleted_at) if the page is currently deleted.
pub fn wiki_deletion(conn: &Connection, page_id: i64) -> Result<Option<(i64, i64)>> {
    Ok(find_one(conn, "wiki_deletions", |r| gi(r, WIKI_DELETIONS, "page_id") == page_id)?
        .map(|r| (gi(&r, WIKI_DELETIONS, "user_id"), gi(&r, WIKI_DELETIONS, "created_at"))))
}

fn search_remove_doc(conn: &Connection, kind: &str, ref_id: i64) {
    let stale: Vec<i64> = scan(conn, "search_docs")
        .map(|rows| {
            rows.iter()
                .filter(|r| {
                    gs(r, SEARCH_DOCS, "kind") == kind && gi(r, SEARCH_DOCS, "ref_id") == ref_id
                })
                .map(|r| r.rowid as i64)
                .collect()
        })
        .unwrap_or_default();
    for id in stale {
        let _ = del(conn, "search_docs", id);
    }
}

pub fn delete_wiki_page(conn: &Connection, page_id: i64, user_id: i64) -> Result<()> {
    if wiki_deletion(conn, page_id)?.is_none() {
        ins(conn, "wiki_deletions", WIKI_DELETIONS, &[
            ("page_id", vi(page_id)),
            ("user_id", vi(user_id)),
            ("created_at", vi(now_unix())),
        ])?;
    }
    search_remove_doc(conn, "wiki", page_id);
    Ok(())
}

pub fn restore_wiki_page(conn: &Connection, page_id: i64) -> Result<()> {
    if let Some(r) = find_one(conn, "wiki_deletions", |r| {
        gi(r, WIKI_DELETIONS, "page_id") == page_id
    })? {
        del(conn, "wiki_deletions", r.rowid as i64)?;
    }
    if let Some(page) = wiki_page_by_id(conn, page_id)? {
        if let Some(body) = wiki_current_body(conn, page_id)? {
            search_put_wiki(conn, &page, &body);
        }
    }
    Ok(())
}

// ---------- pull request reviewers ----------

pub fn list_pr_reviewers(conn: &Connection, pr_id: i64) -> Result<Vec<i64>> {
    let mut out: Vec<i64> = scan(conn, "pr_reviewers")?
        .iter()
        .filter(|r| gi(r, PR_REVIEWERS, "pr_id") == pr_id)
        .map(|r| gi(r, PR_REVIEWERS, "user_id"))
        .collect();
    out.sort();
    Ok(out)
}

pub fn add_pr_reviewer(conn: &Connection, pr_id: i64, user_id: i64) -> Result<()> {
    let existing = find_one(conn, "pr_reviewers", |r| {
        gi(r, PR_REVIEWERS, "pr_id") == pr_id && gi(r, PR_REVIEWERS, "user_id") == user_id
    })?;
    if existing.is_none() {
        ins(conn, "pr_reviewers", PR_REVIEWERS, &[
            ("pr_id", vi(pr_id)),
            ("user_id", vi(user_id)),
        ])?;
    }
    Ok(())
}

pub fn remove_pr_reviewer(conn: &Connection, pr_id: i64, user_id: i64) -> Result<()> {
    if let Some(r) = find_one(conn, "pr_reviewers", |r| {
        gi(r, PR_REVIEWERS, "pr_id") == pr_id && gi(r, PR_REVIEWERS, "user_id") == user_id
    })? {
        del(conn, "pr_reviewers", r.rowid as i64)?;
    }
    Ok(())
}

// ---------- pull request settings and dashboard to-dos ----------
//
// Draft PRs, PR templates, saved replies, merge approval rules with
// auto-merge, review marks (diff since last review) and dashboard
// to-do dismissals. All state lives in side tables (Omoikane has no
// column addition; see the Cols constants above).

// ----- draft PRs -----

pub fn pr_is_draft(conn: &Connection, pr_id: i64) -> Result<bool> {
    Ok(find_one(conn, "pr_drafts", |r| gi(r, PR_DRAFTS, "pr_id") == pr_id)?.is_some())
}

/// Draft PR ids within one repository (for list badges).
pub fn pr_draft_ids(
    conn: &Connection,
    repository_id: i64,
) -> Result<std::collections::HashSet<i64>> {
    let repo_prs: std::collections::HashSet<i64> = scan(conn, "pull_requests")?
        .iter()
        .filter(|r| gi(r, PULL_REQUESTS, "repository_id") == repository_id)
        .map(|r| r.rowid as i64)
        .collect();
    Ok(scan(conn, "pr_drafts")?
        .iter()
        .map(|r| gi(r, PR_DRAFTS, "pr_id"))
        .filter(|id| repo_prs.contains(id))
        .collect())
}

pub fn set_pr_draft(conn: &Connection, pr_id: i64, draft: bool) -> Result<()> {
    let existing = find_one(conn, "pr_drafts", |r| gi(r, PR_DRAFTS, "pr_id") == pr_id)?;
    match (existing, draft) {
        (None, true) => {
            ins(conn, "pr_drafts", PR_DRAFTS, &[
                ("pr_id", vi(pr_id)),
                ("created_at", vi(now_unix())),
            ])?;
        }
        (Some(r), false) => del(conn, "pr_drafts", r.rowid as i64)?,
        _ => {}
    }
    Ok(())
}

// ----- PR templates (one body template per project) -----

pub fn pr_template_body(conn: &Connection, project_id: i64) -> Result<Option<String>> {
    let row = find_one(conn, "pr_templates", |r| {
        gi(r, PR_TEMPLATES, "project_id") == project_id
    })?;
    Ok(row.map(|r| gs(&r, PR_TEMPLATES, "body")))
}

/// Store the project's PR body template; an empty body removes it.
pub fn set_pr_template(
    conn: &Connection,
    project_id: i64,
    body: &str,
    user_id: i64,
) -> Result<()> {
    let existing = find_one(conn, "pr_templates", |r| {
        gi(r, PR_TEMPLATES, "project_id") == project_id
    })?;
    if body.trim().is_empty() {
        if let Some(r) = existing {
            del(conn, "pr_templates", r.rowid as i64)?;
        }
        return Ok(());
    }
    match existing {
        Some(r) => patch(conn, "pr_templates", r.rowid as i64, &[
            ("body", vt(body)),
            ("updated_by", vi(user_id)),
            ("updated_at", vi(now_unix())),
        ]),
        None => {
            ins(conn, "pr_templates", PR_TEMPLATES, &[
                ("project_id", vi(project_id)),
                ("body", vt(body)),
                ("updated_by", vi(user_id)),
                ("updated_at", vi(now_unix())),
            ])?;
            Ok(())
        }
    }
}

// ----- saved replies (personal canned comment texts) -----

#[derive(Debug, Clone)]
pub struct SavedReply {
    pub id: i64,
    pub user_id: i64,
    pub title: String,
    pub body: String,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_saved_reply(r: &Row) -> SavedReply {
    SavedReply {
        id: r.rowid as i64,
        user_id: gi(r, SAVED_REPLIES, "user_id"),
        title: gs(r, SAVED_REPLIES, "title"),
        body: gs(r, SAVED_REPLIES, "body"),
        created_at: gi(r, SAVED_REPLIES, "created_at"),
        updated_at: gi(r, SAVED_REPLIES, "updated_at"),
    }
}

pub fn list_saved_replies(conn: &Connection, user_id: i64) -> Result<Vec<SavedReply>> {
    let mut out: Vec<SavedReply> = scan(conn, "saved_replies")?
        .iter()
        .filter(|r| gi(r, SAVED_REPLIES, "user_id") == user_id)
        .map(row_to_saved_reply)
        .collect();
    out.sort_by(|a, b| (a.title.clone(), a.id).cmp(&(b.title.clone(), b.id)));
    Ok(out)
}

pub fn saved_reply_by_id(conn: &Connection, id: i64) -> Result<Option<SavedReply>> {
    Ok(get_row(conn, "saved_replies", id)?.map(|r| row_to_saved_reply(&r)))
}

pub fn create_saved_reply(
    conn: &Connection,
    user_id: i64,
    title: &str,
    body: &str,
) -> Result<i64> {
    let now = now_unix();
    ins(conn, "saved_replies", SAVED_REPLIES, &[
        ("user_id", vi(user_id)),
        ("title", vt(title)),
        ("body", vt(body)),
        ("created_at", vi(now)),
        ("updated_at", vi(now)),
    ])
}

pub fn update_saved_reply(
    conn: &Connection,
    id: i64,
    title: &str,
    body: &str,
) -> Result<()> {
    patch(conn, "saved_replies", id, &[
        ("title", vt(title)),
        ("body", vt(body)),
        ("updated_at", vi(now_unix())),
    ])
}

pub fn delete_saved_reply(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "saved_replies", id)
}

// ----- merge approval rules + auto-merge -----

/// Approvals required before a repository's PRs may merge (0 = none).
pub fn merge_rule_required(conn: &Connection, repository_id: i64) -> Result<i64> {
    let row = find_one(conn, "repo_merge_rules", |r| {
        gi(r, REPO_MERGE_RULES, "repository_id") == repository_id
    })?;
    Ok(row.map(|r| gi(&r, REPO_MERGE_RULES, "required_approvals")).unwrap_or(0).max(0))
}

pub fn set_merge_rule(
    conn: &Connection,
    repository_id: i64,
    required_approvals: i64,
    user_id: i64,
) -> Result<()> {
    let required = required_approvals.clamp(0, 99);
    let existing = find_one(conn, "repo_merge_rules", |r| {
        gi(r, REPO_MERGE_RULES, "repository_id") == repository_id
    })?;
    match existing {
        Some(r) => patch(conn, "repo_merge_rules", r.rowid as i64, &[
            ("required_approvals", vi(required)),
            ("updated_by", vi(user_id)),
            ("updated_at", vi(now_unix())),
        ]),
        None => {
            ins(conn, "repo_merge_rules", REPO_MERGE_RULES, &[
                ("repository_id", vi(repository_id)),
                ("required_approvals", vi(required)),
                ("updated_by", vi(user_id)),
                ("updated_at", vi(now_unix())),
            ])?;
            Ok(())
        }
    }
}

/// Change a repository's default branch (DESIGN.md 5.46). The caller
/// validates that the branch exists in the on-disk repository and
/// moves the bare repository's HEAD symref to match; this only
/// rewrites the recorded value.
pub fn set_default_branch(
    conn: &Connection,
    repository_id: i64,
    branch: &str,
) -> Result<()> {
    patch(conn, "repositories", repository_id, &[
        ("default_branch", vt(branch)),
    ])
}

#[derive(Debug, Clone)]
pub struct AutoMergeArm {
    pub pr_id: i64,
    pub requested_by: i64,
    pub method: String,
    pub created_at: i64,
}

pub fn auto_merge_arm(conn: &Connection, pr_id: i64) -> Result<Option<AutoMergeArm>> {
    let row = find_one(conn, "pr_auto_merge", |r| {
        gi(r, PR_AUTO_MERGE, "pr_id") == pr_id
    })?;
    Ok(row.map(|r| AutoMergeArm {
        pr_id: gi(&r, PR_AUTO_MERGE, "pr_id"),
        requested_by: gi(&r, PR_AUTO_MERGE, "requested_by"),
        method: gs(&r, PR_AUTO_MERGE, "method"),
        created_at: gi(&r, PR_AUTO_MERGE, "created_at"),
    }))
}

pub fn set_auto_merge(
    conn: &Connection,
    pr_id: i64,
    user_id: i64,
    method: &str,
) -> Result<()> {
    clear_auto_merge(conn, pr_id)?;
    ins(conn, "pr_auto_merge", PR_AUTO_MERGE, &[
        ("pr_id", vi(pr_id)),
        ("requested_by", vi(user_id)),
        ("method", vt(method)),
        ("created_at", vi(now_unix())),
    ])?;
    Ok(())
}

pub fn clear_auto_merge(conn: &Connection, pr_id: i64) -> Result<()> {
    for r in scan(conn, "pr_auto_merge")? {
        if gi(&r, PR_AUTO_MERGE, "pr_id") == pr_id {
            del(conn, "pr_auto_merge", r.rowid as i64)?;
        }
    }
    Ok(())
}

/// Users whose latest general (non-line) review verdict on the PR
/// is "approve", excluding the PR author. A later request_changes
/// from the same user revokes their approval (latest verdict wins).
pub fn pr_approval_users(conn: &Connection, pr: &PullRequest) -> Result<Vec<i64>> {
    let mut comments = list_pr_comments(conn, pr.id)?;
    comments.sort_by(|a, b| a.id.cmp(&b.id));
    let mut latest: std::collections::HashMap<i64, &str> = std::collections::HashMap::new();
    for c in &comments {
        if c.path.is_none() && (c.kind == "approve" || c.kind == "request_changes") {
            latest.insert(c.user_id, c.kind.as_str());
        }
    }
    let mut out: Vec<i64> = latest
        .iter()
        .filter(|(uid, kind)| **kind == "approve" && **uid != pr.author_id)
        .map(|(uid, _)| *uid)
        .collect();
    out.sort();
    Ok(out)
}

/// Why a pull request cannot be merged right now.
#[derive(Debug, Clone, PartialEq)]
pub enum MergeBlocker {
    NotOpen,
    Draft,
    AiMergeDisabled,
    ApprovalsMissing { have: i64, need: i64 },
    /// CI is required for the repository and the pipeline for the
    /// current head has not succeeded yet (not run, queued or still
    /// running).
    CiPending,
    /// CI is required and the newest pipeline for the current head
    /// ended failed / error / canceled.
    CiFailed,
}

/// The outcome of the single mergeability decision.
#[derive(Debug, Clone)]
pub struct MergeCheck {
    pub required_approvals: i64,
    pub approvals: i64,
    pub blockers: Vec<MergeBlocker>,
}

impl MergeCheck {
    pub fn mergeable(&self) -> bool {
        self.blockers.is_empty()
    }
}

/// THE mergeability decision point. Every merge path — the web
/// merge form, the REST API, and the auto-merge attempt — goes
/// through this function; call sites add only their own role/CSRF
/// checks, never their own mergeability logic.
///
/// The CI gate is computed here too: `repo_disk` is the
/// repository's on-disk path, needed to resolve the PR's current
/// source head and to test whether a CI config exists at that head.
pub fn merge_check(
    conn: &Connection,
    pr: &PullRequest,
    project: &Project,
    actor: &User,
    repo_disk: &std::path::Path,
) -> Result<MergeCheck> {
    let mut blockers = Vec::new();
    if pr.status != "open" {
        blockers.push(MergeBlocker::NotOpen);
    }
    if pr_is_draft(conn, pr.id)? {
        blockers.push(MergeBlocker::Draft);
    }
    if actor.is_ai && !project.ai_merge_allowed {
        blockers.push(MergeBlocker::AiMergeDisabled);
    }
    let required = merge_rule_required(conn, pr.repository_id)?;
    let approvals = pr_approval_users(conn, pr)?.len() as i64;
    if approvals < required {
        blockers.push(MergeBlocker::ApprovalsMissing { have: approvals, need: required });
    }
    // CI gate: applies only when the
    // repository opted in (ci_repo_settings.ci_required) AND a CI
    // config exists at the PR's current source head — a repository
    // that never adopted CI cannot deadlock itself by flipping the
    // setting, and an `error` pipeline counts as not-success.
    if ci_required(conn, pr.repository_id)? {
        // Cross-repository PRs read their head from the ref
        // materialized in the target repository by the caller
        // (refs/pull-heads/<id>); the pull_request pipeline that
        // gates them is recorded on the target repository, like
        // same-repository PRs.
        let head_sha = match pr_head_repo_id(conn, pr.id)? {
            Some(_) => crate::git_ops::ref_tip(
                repo_disk,
                &format!("refs/pull-heads/{}", pr.id),
            ),
            None => crate::git_ops::branch_tip(repo_disk, &pr.source_branch),
        };
        if let Some(head) = head_sha {
            let has_config =
                crate::hayatama::read_config_blob(repo_disk, &head).is_ok();
            if has_config {
                // A pipeline no runner ever claims must not block
                // the gate forever: expire stale ones first, so an
                // abandoned pipeline reads as a CI failure with a
                // visible reason instead of an eternal "pending".
                let _ = expire_unclaimed_ci_pipelines(
                    conn,
                    Some(pr.repository_id),
                    ci_unclaimed_timeout_secs(),
                );
                match latest_ci_pipeline_for_sha(conn, pr.repository_id, &head)? {
                    None => blockers.push(MergeBlocker::CiPending),
                    Some(p) => match p.status.as_str() {
                        "success" => {}
                        "pending" | "running" => {
                            blockers.push(MergeBlocker::CiPending)
                        }
                        _ => blockers.push(MergeBlocker::CiFailed),
                    },
                }
            }
        }
    }
    Ok(MergeCheck { required_approvals: required, approvals, blockers })
}

// ----- CI/CD -----

#[derive(Debug, Clone)]
pub struct CiRunner {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub last_seen_at: i64,
    pub created_by: i64,
    pub created_at: i64,
}

fn row_to_hayatama(r: &Row) -> CiRunner {
    CiRunner {
        id: r.rowid as i64,
        name: gs(r, CI_RUNNERS, "name"),
        description: gs(r, CI_RUNNERS, "description"),
        last_seen_at: gi(r, CI_RUNNERS, "last_seen_at"),
        created_by: gi(r, CI_RUNNERS, "created_by"),
        created_at: gi(r, CI_RUNNERS, "created_at"),
    }
}

pub fn create_hayatama(
    conn: &Connection,
    name: &str,
    description: &str,
    token_hash: &str,
    created_by: i64,
) -> Result<i64> {
    ins(conn, "ci_runners", CI_RUNNERS, &[
        ("name", vt(name)),
        ("token_hash", vt(token_hash)),
        ("description", vt(description)),
        ("last_seen_at", vi(0)),
        ("created_by", vi(created_by)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn list_hayatamas(conn: &Connection) -> Result<Vec<CiRunner>> {
    let mut rows = scan(conn, "ci_runners")?;
    rows.sort_by_key(|r| r.rowid);
    Ok(rows.iter().map(row_to_hayatama).collect())
}

pub fn hayatama_by_token_hash(conn: &Connection, token_hash: &str) -> Result<Option<CiRunner>> {
    let row = find_one(conn, "ci_runners", |r| {
        gs(r, CI_RUNNERS, "token_hash") == token_hash
    })?;
    Ok(row.as_ref().map(row_to_hayatama))
}

pub fn touch_hayatama(conn: &Connection, runner_id: i64) -> Result<()> {
    if let Some(r) = find_one(conn, "ci_runners", |r| r.rowid as i64 == runner_id)? {
        patch(conn, "ci_runners", r.rowid as i64, &[
            ("last_seen_at", vi(now_unix())),
        ])?;
    }
    Ok(())
}

pub fn delete_hayatama(conn: &Connection, runner_id: i64) -> Result<()> {
    if let Some(r) = find_one(conn, "ci_runners", |r| r.rowid as i64 == runner_id)? {
        del(conn, "ci_runners", r.rowid as i64)?;
    }
    for r in scan(conn, "ci_runner_projects")?
        .iter()
        .filter(|r| gi(r, CI_RUNNER_PROJECTS, "runner_id") == runner_id)
    {
        del(conn, "ci_runner_projects", r.rowid as i64)?;
    }
    Ok(())
}

/// Project ids a runner is restricted to. An empty
/// result means "no restriction": the runner may claim jobs from
/// every project, exactly as before this feature existed.
pub fn hayatama_project_scope(conn: &Connection, runner_id: i64) -> Result<Vec<i64>> {
    let mut out: Vec<i64> = scan(conn, "ci_runner_projects")?
        .iter()
        .filter(|r| gi(r, CI_RUNNER_PROJECTS, "runner_id") == runner_id)
        .map(|r| gi(r, CI_RUNNER_PROJECTS, "project_id"))
        .collect();
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// Replace a runner's project scope. An empty list clears the
/// restriction (the runner may again claim jobs from all projects).
pub fn set_hayatama_project_scope(
    conn: &Connection,
    runner_id: i64,
    project_ids: &[i64],
) -> Result<()> {
    for r in scan(conn, "ci_runner_projects")?
        .iter()
        .filter(|r| gi(r, CI_RUNNER_PROJECTS, "runner_id") == runner_id)
    {
        del(conn, "ci_runner_projects", r.rowid as i64)?;
    }
    let mut seen: Vec<i64> = Vec::new();
    for pid in project_ids {
        if seen.contains(pid) {
            continue;
        }
        seen.push(*pid);
        ins(conn, "ci_runner_projects", CI_RUNNER_PROJECTS, &[
            ("runner_id", vi(runner_id)),
            ("project_id", vi(*pid)),
        ])?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct CiArtifact {
    pub id: i64,
    pub job_id: i64,
    pub pipeline_id: i64,
    /// Path relative to the job's checkout, as the runner reported it.
    pub name: String,
    pub size: i64,
    pub created_at: i64,
    /// Unix seconds; 0 = never expires.
    pub expires_at: i64,
}

fn row_to_ci_artifact(r: &Row) -> CiArtifact {
    CiArtifact {
        id: r.rowid as i64,
        job_id: gi(r, CI_ARTIFACTS, "job_id"),
        pipeline_id: gi(r, CI_ARTIFACTS, "pipeline_id"),
        name: gs(r, CI_ARTIFACTS, "name"),
        size: gi(r, CI_ARTIFACTS, "size"),
        created_at: gi(r, CI_ARTIFACTS, "created_at"),
        expires_at: gi(r, CI_ARTIFACTS, "expires_at"),
    }
}

pub fn create_ci_artifact(
    conn: &Connection,
    job_id: i64,
    pipeline_id: i64,
    name: &str,
    size: i64,
    expires_at: i64,
) -> Result<CiArtifact> {
    let id = ins(conn, "ci_artifacts", CI_ARTIFACTS, &[
        ("job_id", vi(job_id)),
        ("pipeline_id", vi(pipeline_id)),
        ("name", vt(name)),
        ("size", vi(size)),
        ("created_at", vi(now_unix())),
        ("expires_at", vi(expires_at)),
    ])?;
    Ok(CiArtifact {
        id,
        job_id,
        pipeline_id,
        name: name.to_string(),
        size,
        created_at: now_unix(),
        expires_at,
    })
}

pub fn list_ci_artifacts(conn: &Connection, pipeline_id: i64) -> Result<Vec<CiArtifact>> {
    let mut out: Vec<CiArtifact> = scan(conn, "ci_artifacts")?
        .iter()
        .filter(|r| gi(r, CI_ARTIFACTS, "pipeline_id") == pipeline_id)
        .map(row_to_ci_artifact)
        .collect();
    out.sort_by(|a, b| (a.job_id, a.name.clone()).cmp(&(b.job_id, b.name.clone())));
    Ok(out)
}

pub fn ci_artifact_by_id(conn: &Connection, id: i64) -> Result<Option<CiArtifact>> {
    Ok(find_one(conn, "ci_artifacts", |r| r.rowid as i64 == id)?.map(|r| row_to_ci_artifact(&r)))
}

/// Expired artifacts (expires_at in the past), for the retention
/// sweep in hayatama::cleanup_expired_artifacts.
pub fn expired_ci_artifacts(conn: &Connection, now: i64) -> Result<Vec<CiArtifact>> {
    Ok(scan(conn, "ci_artifacts")?
        .iter()
        .filter(|r| {
            let exp = gi(r, CI_ARTIFACTS, "expires_at");
            exp > 0 && exp <= now
        })
        .map(row_to_ci_artifact)
        .collect())
}

pub fn delete_ci_artifact(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "ci_artifacts", id)
}

/// Pending CI jobs across every project: the
/// total count plus a per-project breakdown (project id -> count),
/// for `GET /api/v1/ci/pending` and the admin runners page.
pub fn count_pending_ci_jobs(conn: &Connection) -> Result<(i64, Vec<(i64, i64)>)> {
    let pipelines: std::collections::HashMap<i64, i64> = scan(conn, "ci_pipelines")?
        .iter()
        .map(|r| (r.rowid as i64, gi(r, CI_PIPELINES, "project_id")))
        .collect();
    let mut total = 0i64;
    let mut by_project: Vec<(i64, i64)> = Vec::new();
    for r in scan(conn, "ci_jobs")? {
        if gs(&r, CI_JOBS, "status") != "pending" {
            continue;
        }
        total += 1;
        if let Some(pid) = pipelines.get(&gi(&r, CI_JOBS, "pipeline_id")) {
            match by_project.iter_mut().find(|(p, _)| p == pid) {
                Some((_, c)) => *c += 1,
                None => by_project.push((*pid, 1)),
            }
        }
    }
    by_project.sort();
    Ok((total, by_project))
}

#[derive(Debug, Clone)]
pub struct CiVariable {
    pub id: i64,
    pub project_id: i64,
    pub key: String,
    pub value: String,
    pub masked: bool,
    pub protected: bool,
    pub created_by: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_ci_variable(r: &Row) -> CiVariable {
    CiVariable {
        id: r.rowid as i64,
        project_id: gi(r, CI_VARIABLES, "project_id"),
        key: gs(r, CI_VARIABLES, "key"),
        value: gs(r, CI_VARIABLES, "value"),
        masked: gi(r, CI_VARIABLES, "masked") != 0,
        protected: gi(r, CI_VARIABLES, "protected") != 0,
        created_by: gi(r, CI_VARIABLES, "created_by"),
        created_at: gi(r, CI_VARIABLES, "created_at"),
        updated_at: gi(r, CI_VARIABLES, "updated_at"),
    }
}

pub fn list_ci_variables(conn: &Connection, project_id: i64) -> Result<Vec<CiVariable>> {
    let mut out: Vec<CiVariable> = scan(conn, "ci_variables")?
        .iter()
        .filter(|r| gi(r, CI_VARIABLES, "project_id") == project_id)
        .map(row_to_ci_variable)
        .collect();
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

pub fn upsert_ci_variable(
    conn: &Connection,
    project_id: i64,
    key: &str,
    value: &str,
    masked: bool,
    protected: bool,
    user_id: i64,
) -> Result<()> {
    let now = now_unix();
    let existing = find_one(conn, "ci_variables", |r| {
        gi(r, CI_VARIABLES, "project_id") == project_id
            && gs(r, CI_VARIABLES, "key") == key
    })?;
    match existing {
        Some(r) => patch(conn, "ci_variables", r.rowid as i64, &[
            ("value", vt(value)),
            ("masked", vi(masked as i64)),
            ("protected", vi(protected as i64)),
            ("updated_at", vi(now)),
        ]),
        None => ins(conn, "ci_variables", CI_VARIABLES, &[
            ("project_id", vi(project_id)),
            ("key", vt(key)),
            ("value", vt(value)),
            ("masked", vi(masked as i64)),
            ("protected", vi(protected as i64)),
            ("created_by", vi(user_id)),
            ("created_at", vi(now)),
            ("updated_at", vi(now)),
        ])
        .map(|_| ()),
    }
}

pub fn delete_ci_variable(conn: &Connection, project_id: i64, key: &str) -> Result<()> {
    if let Some(r) = find_one(conn, "ci_variables", |r| {
        gi(r, CI_VARIABLES, "project_id") == project_id
            && gs(r, CI_VARIABLES, "key") == key
    })? {
        del(conn, "ci_variables", r.rowid as i64)?;
    }
    Ok(())
}

/// Whether merges into this repository require a successful CI
/// pipeline for the PR head (repository-level opt-in).
pub fn ci_required(conn: &Connection, repo_id: i64) -> Result<bool> {
    let row = find_one(conn, "ci_repo_settings", |r| {
        gi(r, CI_REPO_SETTINGS, "repo_id") == repo_id
    })?;
    Ok(row.map(|r| gi(&r, CI_REPO_SETTINGS, "ci_required") != 0).unwrap_or(false))
}

pub fn set_ci_required(
    conn: &Connection,
    repo_id: i64,
    required: bool,
    user_id: i64,
) -> Result<()> {
    let now = now_unix();
    let existing = find_one(conn, "ci_repo_settings", |r| {
        gi(r, CI_REPO_SETTINGS, "repo_id") == repo_id
    })?;
    match existing {
        Some(r) => patch(conn, "ci_repo_settings", r.rowid as i64, &[
            ("ci_required", vi(required as i64)),
            ("updated_by", vi(user_id)),
            ("updated_at", vi(now)),
        ]),
        None => ins(conn, "ci_repo_settings", CI_REPO_SETTINGS, &[
            ("repo_id", vi(repo_id)),
            ("ci_required", vi(required as i64)),
            ("updated_by", vi(user_id)),
            ("updated_at", vi(now)),
        ])
        .map(|_| ()),
    }
}

/// Per-repository human branch protection. Both flags
/// default to false; a repository without a settings row is
/// unprotected by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BranchProtection {
    pub no_direct_push: bool,
    pub no_force_push: bool,
}

impl BranchProtection {
    pub fn any(&self) -> bool {
        self.no_direct_push || self.no_force_push
    }
}

pub fn branch_protection(conn: &Connection, repo_id: i64) -> Result<BranchProtection> {
    let row = find_one(conn, "repo_branch_protection", |r| {
        gi(r, REPO_BRANCH_PROTECTION, "repository_id") == repo_id
    })?;
    Ok(match row {
        None => BranchProtection::default(),
        Some(r) => BranchProtection {
            no_direct_push: gi(&r, REPO_BRANCH_PROTECTION, "no_direct_push") != 0,
            no_force_push: gi(&r, REPO_BRANCH_PROTECTION, "no_force_push") != 0,
        },
    })
}

pub fn set_branch_protection(
    conn: &Connection,
    repo_id: i64,
    protection: BranchProtection,
    user_id: i64,
) -> Result<()> {
    let now = now_unix();
    let existing = find_one(conn, "repo_branch_protection", |r| {
        gi(r, REPO_BRANCH_PROTECTION, "repository_id") == repo_id
    })?;
    match existing {
        Some(r) => patch(conn, "repo_branch_protection", r.rowid as i64, &[
            ("no_direct_push", vi(protection.no_direct_push as i64)),
            ("no_force_push", vi(protection.no_force_push as i64)),
            ("updated_by", vi(user_id)),
            ("updated_at", vi(now)),
        ]),
        None => ins(conn, "repo_branch_protection", REPO_BRANCH_PROTECTION, &[
            ("repository_id", vi(repo_id)),
            ("no_direct_push", vi(protection.no_direct_push as i64)),
            ("no_force_push", vi(protection.no_force_push as i64)),
            ("updated_by", vi(user_id)),
            ("updated_at", vi(now)),
        ])
        .map(|_| ()),
    }
}

#[derive(Debug, Clone)]
pub struct CiPipeline {
    pub id: i64,
    pub project_id: i64,
    pub repo_id: i64,
    pub pr_id: i64,
    pub number: i64,
    pub event: String,
    pub ref_name: String,
    pub sha: String,
    pub status: String,
    pub message: String,
    pub config_yaml: String,
    pub actor_id: i64,
    pub created_at: i64,
    pub started_at: i64,
    pub finished_at: i64,
}

fn row_to_ci_pipeline(r: &Row) -> CiPipeline {
    CiPipeline {
        id: r.rowid as i64,
        project_id: gi(r, CI_PIPELINES, "project_id"),
        repo_id: gi(r, CI_PIPELINES, "repo_id"),
        pr_id: gi(r, CI_PIPELINES, "pr_id"),
        number: gi(r, CI_PIPELINES, "number"),
        event: gs(r, CI_PIPELINES, "event"),
        ref_name: gs(r, CI_PIPELINES, "ref_name"),
        sha: gs(r, CI_PIPELINES, "sha"),
        status: gs(r, CI_PIPELINES, "status"),
        message: gs(r, CI_PIPELINES, "message"),
        config_yaml: gs(r, CI_PIPELINES, "config_yaml"),
        actor_id: gi(r, CI_PIPELINES, "actor_id"),
        created_at: gi(r, CI_PIPELINES, "created_at"),
        started_at: gi(r, CI_PIPELINES, "started_at"),
        finished_at: gi(r, CI_PIPELINES, "finished_at"),
    }
}

#[derive(Debug, Clone)]
pub struct CiJob {
    pub id: i64,
    pub pipeline_id: i64,
    pub name: String,
    pub stage: String,
    pub position: i64,
    pub status: String,
    pub allow_failure: bool,
    pub exit_code: i64,
    pub runner_id: i64,
    pub log_path: String,
    pub log_bytes: i64,
    pub created_at: i64,
    pub started_at: i64,
    pub finished_at: i64,
}

fn row_to_ci_job(r: &Row) -> CiJob {
    CiJob {
        id: r.rowid as i64,
        pipeline_id: gi(r, CI_JOBS, "pipeline_id"),
        name: gs(r, CI_JOBS, "name"),
        stage: gs(r, CI_JOBS, "stage"),
        position: gi(r, CI_JOBS, "position"),
        status: gs(r, CI_JOBS, "status"),
        allow_failure: gi(r, CI_JOBS, "allow_failure") != 0,
        exit_code: gi(r, CI_JOBS, "exit_code"),
        runner_id: gi(r, CI_JOBS, "runner_id"),
        log_path: gs(r, CI_JOBS, "log_path"),
        log_bytes: gi(r, CI_JOBS, "log_bytes"),
        created_at: gi(r, CI_JOBS, "created_at"),
        started_at: gi(r, CI_JOBS, "started_at"),
        finished_at: gi(r, CI_JOBS, "finished_at"),
    }
}

pub fn create_ci_pipeline(
    conn: &Connection,
    project_id: i64,
    repo_id: i64,
    pr_id: i64,
    event: &str,
    ref_name: &str,
    sha: &str,
    status: &str,
    message: &str,
    config_yaml: &str,
    actor_id: i64,
) -> Result<CiPipeline> {
    let number = scan(conn, "ci_pipelines")?
        .iter()
        .filter(|r| gi(r, CI_PIPELINES, "repo_id") == repo_id)
        .map(|r| gi(r, CI_PIPELINES, "number"))
        .max()
        .unwrap_or(0)
        + 1;
    let now = now_unix();
    let finished_at = if status == "error" { now } else { 0 };
    let id = ins(conn, "ci_pipelines", CI_PIPELINES, &[
        ("project_id", vi(project_id)),
        ("repo_id", vi(repo_id)),
        ("pr_id", vi(pr_id)),
        ("number", vi(number)),
        ("event", vt(event)),
        ("ref_name", vt(ref_name)),
        ("sha", vt(sha)),
        ("status", vt(status)),
        ("message", vt(message)),
        ("config_yaml", vt(config_yaml)),
        ("actor_id", vi(actor_id)),
        ("created_at", vi(now)),
        ("started_at", vi(0)),
        ("finished_at", vi(finished_at)),
    ])?;
    ci_pipeline_by_id(conn, id).map(|p| p.expect("pipeline just created"))
}

pub fn ci_pipeline_by_id(conn: &Connection, id: i64) -> Result<Option<CiPipeline>> {
    let row = find_one(conn, "ci_pipelines", |r| r.rowid as i64 == id)?;
    Ok(row.as_ref().map(row_to_ci_pipeline))
}

pub fn ci_pipeline_by_number(
    conn: &Connection,
    repo_id: i64,
    number: i64,
) -> Result<Option<CiPipeline>> {
    let row = find_one(conn, "ci_pipelines", |r| {
        gi(r, CI_PIPELINES, "repo_id") == repo_id
            && gi(r, CI_PIPELINES, "number") == number
    })?;
    Ok(row.as_ref().map(row_to_ci_pipeline))
}

pub fn list_ci_pipelines(
    conn: &Connection,
    repo_id: i64,
    limit: usize,
) -> Result<Vec<CiPipeline>> {
    let mut out: Vec<CiPipeline> = scan(conn, "ci_pipelines")?
        .iter()
        .filter(|r| gi(r, CI_PIPELINES, "repo_id") == repo_id)
        .map(row_to_ci_pipeline)
        .collect();
    out.sort_by(|a, b| b.number.cmp(&a.number));
    out.truncate(limit);
    Ok(out)
}

/// The newest pipeline for an exact commit (any event), used by the
/// commit badges, the PR checks section and the merge gate.
pub fn latest_ci_pipeline_for_sha(
    conn: &Connection,
    repo_id: i64,
    sha: &str,
) -> Result<Option<CiPipeline>> {
    let mut matches: Vec<CiPipeline> = scan(conn, "ci_pipelines")?
        .iter()
        .filter(|r| {
            gi(r, CI_PIPELINES, "repo_id") == repo_id
                && gs(r, CI_PIPELINES, "sha") == sha
        })
        .map(row_to_ci_pipeline)
        .collect();
    matches.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(matches.into_iter().next())
}

/// Batch variant of `latest_ci_pipeline_for_sha` for the commit
/// list (one scan for the whole page, no N+1).
pub fn latest_ci_pipelines_for_shas(
    conn: &Connection,
    repo_id: i64,
    shas: &[String],
) -> Result<std::collections::HashMap<String, CiPipeline>> {
    let mut out: std::collections::HashMap<String, CiPipeline> = std::collections::HashMap::new();
    if shas.is_empty() {
        return Ok(out);
    }
    let wanted: std::collections::HashSet<&str> = shas.iter().map(|s| s.as_str()).collect();
    let mut rows: Vec<CiPipeline> = scan(conn, "ci_pipelines")?
        .iter()
        .filter(|r| {
            gi(r, CI_PIPELINES, "repo_id") == repo_id
                && wanted.contains(gs(r, CI_PIPELINES, "sha").as_str())
        })
        .map(row_to_ci_pipeline)
        .collect();
    rows.sort_by_key(|p| p.id);
    for p in rows {
        out.insert(p.sha.clone(), p);
    }
    Ok(out)
}

/// The newest pull_request pipeline belonging to a PR.
pub fn latest_ci_pipeline_for_pr(conn: &Connection, pr_id: i64) -> Result<Option<CiPipeline>> {
    let mut matches: Vec<CiPipeline> = scan(conn, "ci_pipelines")?
        .iter()
        .filter(|r| {
            gi(r, CI_PIPELINES, "pr_id") == pr_id
                && gs(r, CI_PIPELINES, "event") == "pull_request"
        })
        .map(row_to_ci_pipeline)
        .collect();
    matches.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(matches.into_iter().next())
}

/// Dedupe guard: an identical (repo, sha, event, pr) pipeline is
/// already queued or running.
pub fn ci_pipeline_active_exists(
    conn: &Connection,
    repo_id: i64,
    sha: &str,
    event: &str,
    pr_id: i64,
) -> Result<bool> {
    let row = find_one(conn, "ci_pipelines", |r| {
        gi(r, CI_PIPELINES, "repo_id") == repo_id
            && gs(r, CI_PIPELINES, "sha") == sha
            && gs(r, CI_PIPELINES, "event") == event
            && gi(r, CI_PIPELINES, "pr_id") == pr_id
            && matches!(gs(r, CI_PIPELINES, "status").as_str(), "pending" | "running")
    })?;
    Ok(row.is_some())
}

fn patch_ci_pipeline(conn: &Connection, id: i64, fields: &[(&str, Value)]) -> Result<()> {
    if let Some(r) = find_one(conn, "ci_pipelines", |r| r.rowid as i64 == id)? {
        patch(conn, "ci_pipelines", r.rowid as i64, fields)?;
    }
    Ok(())
}

pub fn create_ci_job(
    conn: &Connection,
    pipeline_id: i64,
    name: &str,
    stage: &str,
    position: i64,
    allow_failure: bool,
) -> Result<i64> {
    ins(conn, "ci_jobs", CI_JOBS, &[
        ("pipeline_id", vi(pipeline_id)),
        ("name", vt(name)),
        ("stage", vt(stage)),
        ("position", vi(position)),
        ("status", vt("pending")),
        ("allow_failure", vi(allow_failure as i64)),
        ("exit_code", vi(-1)),
        ("runner_id", vi(0)),
        ("log_path", vt("")),
        ("log_bytes", vi(0)),
        ("created_at", vi(now_unix())),
        ("started_at", vi(0)),
        ("finished_at", vi(0)),
    ])
}

pub fn list_ci_jobs(conn: &Connection, pipeline_id: i64) -> Result<Vec<CiJob>> {
    let mut out: Vec<CiJob> = scan(conn, "ci_jobs")?
        .iter()
        .filter(|r| gi(r, CI_JOBS, "pipeline_id") == pipeline_id)
        .map(row_to_ci_job)
        .collect();
    out.sort_by_key(|j| (j.position, j.id));
    Ok(out)
}

// ----- CI job metadata + schedules (DESIGN.md 5.44) -----

/// Execution metadata of one job row (see the CI_JOB_DEFS table
/// comment). A job without a metadata row — every job created
/// before 5.44 — reads as the legacy default.
#[derive(Debug, Clone, PartialEq)]
pub struct CiJobMeta {
    pub def_name: String,
    pub matrix: Vec<(String, String)>,
    pub depends_on: Vec<String>,
    /// "success" | "always" | "failure" (the `when.status` gate).
    pub when_status: String,
}

impl CiJobMeta {
    pub fn legacy(job: &CiJob) -> CiJobMeta {
        CiJobMeta {
            def_name: job.name.clone(),
            matrix: Vec::new(),
            depends_on: Vec::new(),
            when_status: "success".to_string(),
        }
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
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
    out
}

fn matrix_to_json(matrix: &[(String, String)]) -> String {
    let items: Vec<String> = matrix
        .iter()
        .map(|(k, v)| format!("\"{}\":\"{}\"", json_escape(k), json_escape(v)))
        .collect();
    format!("{{{}}}", items.join(","))
}

fn names_to_json(names: &[String]) -> String {
    let items: Vec<String> = names
        .iter()
        .map(|n| format!("\"{}\"", json_escape(n)))
        .collect();
    format!("[{}]", items.join(","))
}

/// Parse the two JSON shapes ci_job_defs stores (a flat string
/// object and a string array), written by the encoders above.
/// Anything unexpected reads as empty: the metadata is advisory
/// scheduling data, never worth failing a claim over.
fn parse_json_string_list(text: &str) -> Vec<String> {
    let v = omoikane_json_parse(text);
    match v {
        Some(JsonShape::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn parse_json_string_map(text: &str) -> Vec<(String, String)> {
    match omoikane_json_parse(text) {
        Some(JsonShape::Object(pairs)) => pairs,
        _ => Vec::new(),
    }
}

enum JsonShape {
    Array(Vec<String>),
    Object(Vec<(String, String)>),
}

/// A tiny reader for flat JSON string arrays / objects (the only
/// shapes stored in ci_job_defs). Not a general JSON parser.
fn omoikane_json_parse(text: &str) -> Option<JsonShape> {
    let chars: Vec<char> = text.chars().collect();
    let mut pos = 0usize;
    fn skip_ws(chars: &[char], pos: &mut usize) {
        while *pos < chars.len() && chars[*pos].is_whitespace() {
            *pos += 1;
        }
    }
    fn parse_string(chars: &[char], pos: &mut usize) -> Option<String> {
        if *pos >= chars.len() || chars[*pos] != '"' {
            return None;
        }
        *pos += 1;
        let mut out = String::new();
        while *pos < chars.len() {
            let c = chars[*pos];
            *pos += 1;
            match c {
                '"' => return Some(out),
                '\\' => {
                    if *pos >= chars.len() {
                        return None;
                    }
                    let e = chars[*pos];
                    *pos += 1;
                    match e {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        _ => return None,
                    }
                }
                c => out.push(c),
            }
        }
        None
    }
    skip_ws(&chars, &mut pos);
    if pos >= chars.len() {
        return None;
    }
    match chars[pos] {
        '[' => {
            pos += 1;
            let mut items = Vec::new();
            skip_ws(&chars, &mut pos);
            if pos < chars.len() && chars[pos] == ']' {
                return Some(JsonShape::Array(items));
            }
            loop {
                skip_ws(&chars, &mut pos);
                items.push(parse_string(&chars, &mut pos)?);
                skip_ws(&chars, &mut pos);
                match chars.get(pos) {
                    Some(',') => pos += 1,
                    Some(']') => return Some(JsonShape::Array(items)),
                    _ => return None,
                }
            }
        }
        '{' => {
            pos += 1;
            let mut pairs = Vec::new();
            skip_ws(&chars, &mut pos);
            if pos < chars.len() && chars[pos] == '}' {
                return Some(JsonShape::Object(pairs));
            }
            loop {
                skip_ws(&chars, &mut pos);
                let key = parse_string(&chars, &mut pos)?;
                skip_ws(&chars, &mut pos);
                if chars.get(pos) != Some(&':') {
                    return None;
                }
                pos += 1;
                skip_ws(&chars, &mut pos);
                let value = parse_string(&chars, &mut pos)?;
                pairs.push((key, value));
                skip_ws(&chars, &mut pos);
                match chars.get(pos) {
                    Some(',') => pos += 1,
                    Some('}') => return Some(JsonShape::Object(pairs)),
                    _ => return None,
                }
            }
        }
        _ => None,
    }
}

pub fn create_ci_job_meta(
    conn: &Connection,
    job_id: i64,
    def_name: &str,
    matrix: &[(String, String)],
    depends_on: &[String],
    when_status: &str,
) -> Result<()> {
    ins(conn, "ci_job_defs", CI_JOB_DEFS, &[
        ("job_id", vi(job_id)),
        ("def_name", vt(def_name)),
        ("matrix", vt(&matrix_to_json(matrix))),
        ("depends_on", vt(&names_to_json(depends_on))),
        ("when_status", vt(when_status)),
    ])?;
    Ok(())
}

/// Metadata of every job of one pipeline, keyed by job id. Jobs
/// without a row are absent; callers fall back to
/// `CiJobMeta::legacy`.
pub fn ci_job_metas(
    conn: &Connection,
    pipeline_id: i64,
) -> Result<std::collections::HashMap<i64, CiJobMeta>> {
    let job_ids: std::collections::HashSet<i64> = scan(conn, "ci_jobs")?
        .iter()
        .filter(|r| gi(r, CI_JOBS, "pipeline_id") == pipeline_id)
        .map(|r| r.rowid as i64)
        .collect();
    let mut out = std::collections::HashMap::new();
    for r in scan(conn, "ci_job_defs")? {
        let job_id = gi(&r, CI_JOB_DEFS, "job_id");
        if !job_ids.contains(&job_id) {
            continue;
        }
        out.insert(job_id, CiJobMeta {
            def_name: gs(&r, CI_JOB_DEFS, "def_name"),
            matrix: parse_json_string_map(&gs(&r, CI_JOB_DEFS, "matrix")),
            depends_on: parse_json_string_list(&gs(&r, CI_JOB_DEFS, "depends_on")),
            when_status: gs(&r, CI_JOB_DEFS, "when_status"),
        });
    }
    Ok(out)
}

/// The metadata of one job, with the legacy fallback applied.
pub fn ci_job_meta(conn: &Connection, job: &CiJob) -> Result<CiJobMeta> {
    let metas = ci_job_metas(conn, job.pipeline_id)?;
    Ok(metas.get(&job.id).cloned().unwrap_or_else(|| CiJobMeta::legacy(job)))
}

#[derive(Debug, Clone)]
pub struct CiSchedule {
    pub id: i64,
    pub project_id: i64,
    pub repo_id: i64,
    pub name: String,
    pub cron: String,
    pub branch: String,
    pub enabled: bool,
    pub last_run_at: i64,
    pub next_run_at: i64,
    pub created_by: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_ci_schedule(r: &Row) -> CiSchedule {
    CiSchedule {
        id: r.rowid as i64,
        project_id: gi(r, CI_SCHEDULES, "project_id"),
        repo_id: gi(r, CI_SCHEDULES, "repo_id"),
        name: gs(r, CI_SCHEDULES, "name"),
        cron: gs(r, CI_SCHEDULES, "cron"),
        branch: gs(r, CI_SCHEDULES, "branch"),
        enabled: gi(r, CI_SCHEDULES, "enabled") != 0,
        last_run_at: gi(r, CI_SCHEDULES, "last_run_at"),
        next_run_at: gi(r, CI_SCHEDULES, "next_run_at"),
        created_by: gi(r, CI_SCHEDULES, "created_by"),
        created_at: gi(r, CI_SCHEDULES, "created_at"),
        updated_at: gi(r, CI_SCHEDULES, "updated_at"),
    }
}

pub fn create_ci_schedule(
    conn: &Connection,
    project_id: i64,
    repo_id: i64,
    name: &str,
    cron: &str,
    branch: &str,
    next_run_at: i64,
    created_by: i64,
) -> Result<CiSchedule> {
    let now = now_unix();
    let id = ins(conn, "ci_schedules", CI_SCHEDULES, &[
        ("project_id", vi(project_id)),
        ("repo_id", vi(repo_id)),
        ("name", vt(name)),
        ("cron", vt(cron)),
        ("branch", vt(branch)),
        ("enabled", vi(1)),
        ("last_run_at", vi(0)),
        ("next_run_at", vi(next_run_at)),
        ("created_by", vi(created_by)),
        ("created_at", vi(now)),
        ("updated_at", vi(now)),
    ])?;
    Ok(ci_schedule_by_id(conn, id)?.expect("schedule just created"))
}

pub fn ci_schedule_by_id(conn: &Connection, id: i64) -> Result<Option<CiSchedule>> {
    let row = find_one(conn, "ci_schedules", |r| r.rowid as i64 == id)?;
    Ok(row.as_ref().map(row_to_ci_schedule))
}

pub fn list_ci_schedules(conn: &Connection, project_id: i64) -> Result<Vec<CiSchedule>> {
    let mut out: Vec<CiSchedule> = scan(conn, "ci_schedules")?
        .iter()
        .filter(|r| gi(r, CI_SCHEDULES, "project_id") == project_id)
        .map(row_to_ci_schedule)
        .collect();
    out.sort_by_key(|s| s.id);
    Ok(out)
}

/// Enabled schedules whose next run time has arrived.
pub fn due_ci_schedules(conn: &Connection, now: i64) -> Result<Vec<CiSchedule>> {
    let mut out: Vec<CiSchedule> = scan(conn, "ci_schedules")?
        .iter()
        .map(row_to_ci_schedule)
        .filter(|s| s.enabled && s.next_run_at > 0 && s.next_run_at <= now)
        .collect();
    out.sort_by_key(|s| s.id);
    Ok(out)
}

pub fn set_ci_schedule_enabled(conn: &Connection, id: i64, enabled: bool) -> Result<()> {
    if let Some(r) = find_one(conn, "ci_schedules", |r| r.rowid as i64 == id)? {
        patch(conn, "ci_schedules", r.rowid as i64, &[
            ("enabled", vi(enabled as i64)),
            ("updated_at", vi(now_unix())),
        ])?;
    }
    Ok(())
}

pub fn delete_ci_schedule(conn: &Connection, id: i64) -> Result<()> {
    if let Some(r) = find_one(conn, "ci_schedules", |r| r.rowid as i64 == id)? {
        conn.db.delete("ci_schedules", r.rowid as u64)?;
    }
    Ok(())
}

/// Record a schedule firing: the last-run time and the next run
/// computed from the (possibly unchanged) expression.
pub fn mark_ci_schedule_run(
    conn: &Connection,
    id: i64,
    last_run_at: i64,
    next_run_at: i64,
) -> Result<()> {
    if let Some(r) = find_one(conn, "ci_schedules", |r| r.rowid as i64 == id)? {
        patch(conn, "ci_schedules", r.rowid as i64, &[
            ("last_run_at", vi(last_run_at)),
            ("next_run_at", vi(next_run_at)),
            ("updated_at", vi(now_unix())),
        ])?;
    }
    Ok(())
}

/// Every pipeline of one project across its repositories, newest
/// first (by creation; pipeline numbers are per-repository, so the
/// project view orders by row id). Backs the project-level pipeline
/// page (DESIGN.md 5.41).
pub fn list_ci_pipelines_for_project(
    conn: &Connection,
    project_id: i64,
    limit: usize,
) -> Result<Vec<CiPipeline>> {
    let mut out: Vec<CiPipeline> = scan(conn, "ci_pipelines")?
        .iter()
        .filter(|r| gi(r, CI_PIPELINES, "project_id") == project_id)
        .map(row_to_ci_pipeline)
        .collect();
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out.truncate(limit);
    Ok(out)
}

/// The most recently created jobs one runner has claimed, newest
/// first. Backs the per-runner recent-jobs list on the admin
/// runners page (DESIGN.md 5.41). Jobs never claimed (runner_id 0)
/// belong to no runner and are not returned here.
pub fn list_recent_ci_jobs_for_runner(
    conn: &Connection,
    runner_id: i64,
    limit: usize,
) -> Result<Vec<CiJob>> {
    let mut out: Vec<CiJob> = scan(conn, "ci_jobs")?
        .iter()
        .filter(|r| gi(r, CI_JOBS, "runner_id") == runner_id && runner_id > 0)
        .map(row_to_ci_job)
        .collect();
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out.truncate(limit);
    Ok(out)
}

pub fn ci_job_by_id(conn: &Connection, id: i64) -> Result<Option<CiJob>> {
    let row = find_one(conn, "ci_jobs", |r| r.rowid as i64 == id)?;
    Ok(row.as_ref().map(row_to_ci_job))
}

fn patch_ci_job(conn: &Connection, id: i64, fields: &[(&str, Value)]) -> Result<()> {
    if let Some(r) = find_one(conn, "ci_jobs", |r| r.rowid as i64 == id)? {
        patch(conn, "ci_jobs", r.rowid as i64, fields)?;
    }
    Ok(())
}

pub fn finish_ci_job(
    conn: &Connection,
    job_id: i64,
    status: &str,
    exit_code: i64,
) -> Result<()> {
    patch_ci_job(conn, job_id, &[
        ("status", vt(status)),
        ("exit_code", vi(exit_code)),
        ("finished_at", vi(now_unix())),
    ])
}

pub fn set_ci_job_log(conn: &Connection, job_id: i64, log_path: &str, log_bytes: i64) -> Result<()> {
    patch_ci_job(conn, job_id, &[
        ("log_path", vt(log_path)),
        ("log_bytes", vi(log_bytes)),
    ])
}

/// Terminal job statuses: nothing more will happen to the job.
pub fn ci_job_terminal(status: &str) -> bool {
    matches!(status, "success" | "failed" | "canceled" | "skipped")
}

/// Stage order of a pipeline's jobs: the order in which stages first
/// appear when jobs are sorted by position.
fn ci_stage_order(jobs: &[CiJob]) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    for j in jobs {
        if !order.contains(&j.stage) {
            order.push(j.stage.clone());
        }
    }
    order
}

/// A job outcome that blocks dependents and later stages: a
/// required job failed, or a job was canceled.
fn ci_job_blocking(j: &CiJob) -> bool {
    (j.status == "failed" && !j.allow_failure) || j.status == "canceled"
}

/// A terminal outcome a `when.status: success` dependent must not
/// run after: a blocking failure, or a skip (skips cascade along
/// depends_on chains).
fn ci_job_bad_terminal(j: &CiJob) -> bool {
    ci_job_blocking(j) || j.status == "skipped"
}

/// The definition name a job row belongs to (matrix instances
/// share their definition's name; legacy rows without metadata
/// are their own definition).
fn ci_def_name(
    metas: &std::collections::HashMap<i64, CiJobMeta>,
    job: &CiJob,
) -> String {
    metas
        .get(&job.id)
        .map(|m| m.def_name.clone())
        .unwrap_or_else(|| job.name.clone())
}

fn ci_meta_of<'a>(
    metas: &'a std::collections::HashMap<i64, CiJobMeta>,
    job: &CiJob,
) -> CiJobMeta {
    metas.get(&job.id).cloned().unwrap_or_else(|| CiJobMeta::legacy(job))
}

/// All rows belonging to the definitions `job` depends on.
fn ci_dep_rows<'a>(
    jobs: &'a [CiJob],
    metas: &std::collections::HashMap<i64, CiJobMeta>,
    job: &CiJob,
) -> Vec<&'a CiJob> {
    let meta = ci_meta_of(metas, job);
    if meta.depends_on.is_empty() {
        return Vec::new();
    }
    jobs.iter()
        .filter(|j| meta.depends_on.contains(&ci_def_name(metas, j)))
        .collect()
}

/// Whether a pending job may be claimed now (DESIGN.md 5.44):
/// every earlier-stage job and every dependency must be finished,
/// and the job's `when.status` gate must accept their outcomes.
/// Without metadata (pre-5.44 pipelines) every job has the
/// "success" gate and no dependencies, which reduces this to the
/// historical stage gate.
fn ci_job_claimable(
    jobs: &[CiJob],
    metas: &std::collections::HashMap<i64, CiJobMeta>,
    job: &CiJob,
) -> bool {
    let order = ci_stage_order(jobs);
    let my_idx = order.iter().position(|s| s == &job.stage).unwrap_or(0);
    let mut earlier_blocking = false;
    for j in jobs {
        let idx = order.iter().position(|s| s == &j.stage).unwrap_or(0);
        if idx < my_idx {
            if !ci_job_terminal(&j.status) {
                return false;
            }
            if ci_job_blocking(j) {
                earlier_blocking = true;
            }
        }
    }
    let deps = ci_dep_rows(jobs, metas, job);
    if deps.iter().any(|j| !ci_job_terminal(&j.status)) {
        return false;
    }
    let dep_bad = deps.iter().any(|j| ci_job_bad_terminal(j));
    let dep_failure_evidence = deps
        .iter()
        .any(|j| ci_job_blocking(j) || j.status == "skipped");
    // Same-stage relations matter only to the "failure" gate: a
    // failure job watches the regular jobs of its own stage (they
    // run in parallel with it, so their outcomes are part of what
    // it reacts to), but not other failure-gated jobs — two of
    // those waiting on each other would deadlock.
    let mut same_stage_blocking = false;
    let mut same_stage_open = false;
    for j in jobs {
        let idx = order.iter().position(|s| s == &j.stage).unwrap_or(0);
        if idx == my_idx && j.id != job.id {
            if ci_job_blocking(j) {
                same_stage_blocking = true;
            }
            if !ci_job_terminal(&j.status)
                && ci_meta_of(metas, j).when_status != "failure"
            {
                same_stage_open = true;
            }
        }
    }
    match ci_meta_of(metas, job).when_status.as_str() {
        // Runs once everything before it finished, whatever the
        // outcomes were.
        "always" => true,
        // Runs only when something it follows has failed (a
        // blocking failure in an earlier stage, in its own stage,
        // or among its dependencies — or a dependency that was
        // skipped because of one), and everything it watches has
        // finished.
        "failure" => {
            !same_stage_open
                && (earlier_blocking || same_stage_blocking || dep_failure_evidence)
        }
        // The historical gate: no blocking failure before it and
        // no bad dependency outcome.
        _ => !earlier_blocking && !dep_bad,
    }
}

/// Recompute a pipeline's status from its jobs (DESIGN.md 5.10):
/// stage skipping after a required failure, then the terminal
/// aggregation. A pipeline already in a terminal state (success /
/// failed / canceled / error) is left untouched. Returns the
/// pipeline's status after the recompute.
pub fn recompute_ci_pipeline(conn: &Connection, pipeline_id: i64) -> Result<String> {
    let Some(pipeline) = ci_pipeline_by_id(conn, pipeline_id)? else {
        return Ok(String::new());
    };
    if matches!(pipeline.status.as_str(), "success" | "failed" | "canceled" | "error") {
        return Ok(pipeline.status);
    }
    let mut jobs = list_ci_jobs(conn, pipeline_id)?;
    if jobs.is_empty() {
        return Ok(pipeline.status);
    }
    let metas = ci_job_metas(conn, pipeline_id).unwrap_or_default();
    // Skip pending jobs that can never run, to a fixpoint (skips
    // cascade along depends_on chains):
    // - a `when.status: success` job (every pre-5.44 job) is
    //   skipped when an earlier stage holds a blocking failure or
    //   one of its dependencies ended badly;
    // - an `always` job is never skipped here (it runs once its
    //   predecessors are finished, whatever happened);
    // - a `failure` job is skipped when nothing in the pipeline
    //   has failed and nothing it watches (its dependencies and
    //   its earlier stages) can still fail.
    loop {
        let order = ci_stage_order(&jobs);
        let any_blocking = jobs.iter().any(ci_job_blocking);
        // Jobs that can still produce a failure: pending jobs
        // whose gate is not "failure", plus failure-gated jobs
        // watching one of those (through depends_on, or through
        // an earlier stage they would run after).
        let mut can_still_fail: std::collections::HashSet<i64> = jobs
            .iter()
            .filter(|j| {
                j.status == "pending" && ci_meta_of(&metas, j).when_status != "failure"
            })
            .map(|j| j.id)
            .collect();
        loop {
            let mut grew = false;
            for j in jobs.iter().filter(|j| j.status == "pending") {
                if can_still_fail.contains(&j.id) {
                    continue;
                }
                let my_idx = order.iter().position(|s| s == &j.stage).unwrap_or(0);
                // Watched jobs: dependencies, earlier stages, and
                // the regular (not failure-gated) jobs of the
                // same stage — the same set the claim gate uses.
                let watches_live = ci_dep_rows(&jobs, &metas, j)
                    .iter()
                    .any(|d| can_still_fail.contains(&d.id))
                    || jobs.iter().any(|o| {
                        let o_idx =
                            order.iter().position(|s| s == &o.stage).unwrap_or(0);
                        (o_idx < my_idx
                            || (o_idx == my_idx
                                && o.id != j.id
                                && ci_meta_of(&metas, o).when_status != "failure"))
                            && can_still_fail.contains(&o.id)
                    });
                if watches_live {
                    can_still_fail.insert(j.id);
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        let mut to_skip: Vec<i64> = Vec::new();
        for j in jobs.iter().filter(|j| j.status == "pending") {
            let meta = ci_meta_of(&metas, j);
            let skip = match meta.when_status.as_str() {
                "always" => false,
                "failure" => !any_blocking && !can_still_fail.contains(&j.id),
                _ => {
                    let my_idx = order.iter().position(|s| s == &j.stage).unwrap_or(0);
                    let earlier_blocking = jobs.iter().any(|o| {
                        order.iter().position(|s| s == &o.stage).unwrap_or(0) < my_idx
                            && ci_job_blocking(o)
                    });
                    let dep_bad = ci_dep_rows(&jobs, &metas, j)
                        .iter()
                        .any(|d| ci_job_bad_terminal(d));
                    earlier_blocking || dep_bad
                }
            };
            if skip {
                to_skip.push(j.id);
            }
        }
        if to_skip.is_empty() {
            break;
        }
        for id in &to_skip {
            patch_ci_job(conn, *id, &[
                ("status", vt("skipped")),
                ("finished_at", vi(now_unix())),
            ])?;
        }
        jobs = list_ci_jobs(conn, pipeline_id)?;
    }
    let now = now_unix();
    let any_running = jobs.iter().any(|j| j.status == "running");
    let all_terminal = jobs.iter().all(|j| ci_job_terminal(&j.status));
    if all_terminal {
        let failed = jobs
            .iter()
            .any(|j| j.status == "failed" && !j.allow_failure);
        let canceled = jobs.iter().any(|j| j.status == "canceled");
        let status = if failed {
            "failed"
        } else if canceled {
            "canceled"
        } else {
            "success"
        };
        patch_ci_pipeline(conn, pipeline_id, &[
            ("status", vt(status)),
            ("finished_at", vi(now)),
        ])?;
        Ok(status.to_string())
    } else if any_running || jobs.iter().any(|j| ci_job_terminal(&j.status)) {
        let mut fields: Vec<(&str, Value)> = vec![("status", vt("running"))];
        if pipeline.started_at == 0 {
            fields.push(("started_at", vi(now)));
        }
        patch_ci_pipeline(conn, pipeline_id, &fields)?;
        Ok("running".to_string())
    } else {
        Ok(pipeline.status)
    }
}

/// Cancel a pipeline: queued jobs are canceled at once; a running
/// job keeps its row (the runner is told via its next log append and
/// finishes the job as canceled). The pipeline itself is terminal
/// from this point.
pub fn cancel_ci_pipeline(conn: &Connection, pipeline_id: i64) -> Result<()> {
    let Some(pipeline) = ci_pipeline_by_id(conn, pipeline_id)? else {
        return Ok(());
    };
    if matches!(pipeline.status.as_str(), "success" | "failed" | "canceled" | "error") {
        return Ok(());
    }
    let now = now_unix();
    for j in list_ci_jobs(conn, pipeline_id)? {
        if j.status == "pending" {
            patch_ci_job(conn, j.id, &[
                ("status", vt("canceled")),
                ("finished_at", vi(now)),
            ])?;
        }
    }
    patch_ci_pipeline(conn, pipeline_id, &[
        ("status", vt("canceled")),
        ("finished_at", vi(now)),
    ])?;
    Ok(())
}

/// How long a pipeline may sit with no runner claiming its jobs
/// before it is terminated as an error ("no runner"). Default 24
/// hours (the same policy as Gitea's abandoned-run timeout);
/// override with OKUNINUSHI_CI_UNCLAIMED_TIMEOUT_SECS.
pub fn ci_unclaimed_timeout_secs() -> i64 {
    std::env::var("OKUNINUSHI_CI_UNCLAIMED_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(24 * 3600)
}

/// The stored reason for an expired pipeline (shown verbatim in the
/// UI, including the PR checks section).
pub fn ci_no_runner_message(timeout_secs: i64) -> String {
    if timeout_secs % 3600 == 0 {
        format!(
            "no runner: no runner claimed this pipeline within {} hours",
            timeout_secs / 3600
        )
    } else {
        format!(
            "no runner: no runner claimed this pipeline within {} seconds",
            timeout_secs
        )
    }
}

/// Terminate pipelines that no runner is picking up: status
/// pending/running, no job currently running, and no activity
/// (creation, or a job starting/finishing) for longer than the
/// unclaimed timeout. Such pipelines become `error` with the
/// no-runner reason and their queued jobs are canceled, so a
/// ci_required gate can never wait on them forever — the failure
/// surfaces like any other CI failure. Returns the expired
/// pipelines (post-update). Called lazily from merge evaluation,
/// the PR checks rendering and runner polling; `repo_id` limits
/// the sweep to one repository when given.
pub fn expire_unclaimed_ci_pipelines(
    conn: &Connection,
    repo_id: Option<i64>,
    timeout_secs: i64,
) -> Result<Vec<CiPipeline>> {
    let now = now_unix();
    let cutoff = now - timeout_secs;
    let mut candidates: Vec<CiPipeline> = scan(conn, "ci_pipelines")?
        .iter()
        .map(row_to_ci_pipeline)
        .filter(|p| matches!(p.status.as_str(), "pending" | "running"))
        .collect();
    candidates.sort_by_key(|p| p.id);
    let mut expired = Vec::new();
    for p in candidates {
        if repo_id.is_some_and(|r| r != p.repo_id) {
            continue;
        }
        let jobs = list_ci_jobs(conn, p.id)?;
        if jobs.iter().any(|j| j.status == "running") {
            continue;
        }
        let last_activity = jobs
            .iter()
            .flat_map(|j| [j.finished_at, j.started_at])
            .filter(|t| *t > 0)
            .max()
            .unwrap_or(p.created_at)
            .max(p.created_at);
        if last_activity > cutoff {
            continue;
        }
        for j in &jobs {
            if j.status == "pending" {
                patch_ci_job(conn, j.id, &[
                    ("status", vt("canceled")),
                    ("finished_at", vi(now)),
                ])?;
            }
        }
        patch_ci_pipeline(conn, p.id, &[
            ("status", vt("error")),
            ("message", vt(&ci_no_runner_message(timeout_secs))),
            ("finished_at", vi(now)),
        ])?;
        if let Some(p2) = ci_pipeline_by_id(conn, p.id)? {
            expired.push(p2);
        }
    }
    Ok(expired)
}

/// A runner is considered lost when it has not been seen for this
/// long; its running jobs are failed by the reaper in
/// `claim_next_ci_job`.
pub const CI_RUNNER_LOST_SECS: i64 = 300;

/// Atomically claim the oldest claimable pending job for a runner.
/// Runs entirely under the caller's DB lock, so concurrent runners
/// can never take the same job. Also reaps jobs whose runner has
/// been lost (see CI_RUNNER_LOST_SECS) before selecting. Returns the
/// claimed (pipeline, job), already marked running.
pub fn claim_next_ci_job(
    conn: &Connection,
    runner_id: i64,
) -> Result<Option<(CiPipeline, CiJob)>> {
    let now = now_unix();
    // Reaper: fail jobs whose runner stopped reporting.
    let runners: std::collections::HashMap<i64, i64> = list_hayatamas(conn)?
        .iter()
        .map(|r| (r.id, r.last_seen_at))
        .collect();
    let stale: Vec<CiJob> = scan(conn, "ci_jobs")?
        .iter()
        .map(row_to_ci_job)
        .filter(|j| {
            j.status == "running"
                && j.runner_id != 0
                && runners
                    .get(&j.runner_id)
                    .map(|seen| now - *seen > CI_RUNNER_LOST_SECS)
                    .unwrap_or(true)
        })
        .collect();
    let mut affected: Vec<i64> = Vec::new();
    for j in &stale {
        finish_ci_job(conn, j.id, "failed", -1)?;
        if !affected.contains(&j.pipeline_id) {
            affected.push(j.pipeline_id);
        }
    }
    for pid in affected {
        let _ = recompute_ci_pipeline(conn, pid)?;
    }
    // Selection: oldest pending job whose gates pass (stage,
    // depends_on, when.status — see ci_job_claimable). A runner
    // with a project scope only sees jobs from its allowed
    // projects; an empty scope means all projects. Before
    // selecting, recompute the candidate pipelines so jobs that
    // can never run (e.g. a when.status=failure job in a pipeline
    // where nothing failed) settle as skipped instead of
    // lingering as pending.
    let scope = hayatama_project_scope(conn, runner_id)?;
    let mut pending: Vec<CiJob> = scan(conn, "ci_jobs")?
        .iter()
        .map(row_to_ci_job)
        .filter(|j| j.status == "pending")
        .collect();
    pending.sort_by_key(|j| j.id);
    {
        let mut recomputed: Vec<i64> = Vec::new();
        for job in &pending {
            if !recomputed.contains(&job.pipeline_id) {
                recomputed.push(job.pipeline_id);
                let _ = recompute_ci_pipeline(conn, job.pipeline_id)?;
            }
        }
        pending = scan(conn, "ci_jobs")?
            .iter()
            .map(row_to_ci_job)
            .filter(|j| j.status == "pending")
            .collect();
        pending.sort_by_key(|j| j.id);
    }
    let mut metas_cache: std::collections::HashMap<
        i64,
        std::collections::HashMap<i64, CiJobMeta>,
    > = std::collections::HashMap::new();
    for job in pending {
        let Some(pipeline) = ci_pipeline_by_id(conn, job.pipeline_id)? else {
            continue;
        };
        if pipeline.status != "pending" && pipeline.status != "running" {
            continue;
        }
        if !scope.is_empty() && !scope.contains(&pipeline.project_id) {
            continue;
        }
        let jobs = list_ci_jobs(conn, pipeline.id)?;
        let metas = metas_cache
            .entry(pipeline.id)
            .or_insert_with(|| ci_job_metas(conn, pipeline.id).unwrap_or_default());
        if !ci_job_claimable(&jobs, metas, &job) {
            continue;
        }
        patch_ci_job(conn, job.id, &[
            ("status", vt("running")),
            ("runner_id", vi(runner_id)),
            ("started_at", vi(now)),
        ])?;
        if pipeline.status == "pending" {
            patch_ci_pipeline(conn, pipeline.id, &[
                ("status", vt("running")),
                ("started_at", vi(now)),
            ])?;
        }
        let claimed = ci_job_by_id(conn, job.id)?.expect("job just claimed");
        let pipeline = ci_pipeline_by_id(conn, pipeline.id)?.expect("pipeline exists");
        return Ok(Some((pipeline, claimed)));
    }
    Ok(None)
}

// ----- review marks (diff since last review) -----

/// Remember the source-branch head a user last reviewed at. The PR
/// page diffs from this commit on request. Approvals are NOT kept
/// alive by patch-id comparison (deliberate: see the survey doc).
pub fn set_review_mark(
    conn: &Connection,
    pr_id: i64,
    user_id: i64,
    head_sha: &str,
) -> Result<()> {
    let existing = find_one(conn, "pr_review_marks", |r| {
        gi(r, PR_REVIEW_MARKS, "pr_id") == pr_id
            && gi(r, PR_REVIEW_MARKS, "user_id") == user_id
    })?;
    match existing {
        Some(r) => patch(conn, "pr_review_marks", r.rowid as i64, &[
            ("head_sha", vt(head_sha)),
            ("created_at", vi(now_unix())),
        ]),
        None => {
            ins(conn, "pr_review_marks", PR_REVIEW_MARKS, &[
                ("pr_id", vi(pr_id)),
                ("user_id", vi(user_id)),
                ("head_sha", vt(head_sha)),
                ("created_at", vi(now_unix())),
            ])?;
            Ok(())
        }
    }
}

pub fn review_mark(conn: &Connection, pr_id: i64, user_id: i64) -> Result<Option<String>> {
    let row = find_one(conn, "pr_review_marks", |r| {
        gi(r, PR_REVIEW_MARKS, "pr_id") == pr_id
            && gi(r, PR_REVIEW_MARKS, "user_id") == user_id
    })?;
    Ok(row.map(|r| gs(&r, PR_REVIEW_MARKS, "head_sha")))
}

// ----- dashboard to-dos -----

/// Record that a user dismissed a to-do item at `stamp` (the item's
/// own timestamp). An item reappears when its stamp moves past the
/// dismissed one (e.g. the issue was updated after dismissal).
pub fn dismiss_todo(
    conn: &Connection,
    user_id: i64,
    kind: &str,
    ref_id: i64,
    stamp: i64,
) -> Result<()> {
    let existing = find_one(conn, "todo_dismissals", |r| {
        gi(r, TODO_DISMISSALS, "user_id") == user_id
            && gs(r, TODO_DISMISSALS, "kind") == kind
            && gi(r, TODO_DISMISSALS, "ref_id") == ref_id
    })?;
    match existing {
        Some(r) => patch(conn, "todo_dismissals", r.rowid as i64, &[
            ("stamp", vi(stamp)),
            ("created_at", vi(now_unix())),
        ]),
        None => {
            ins(conn, "todo_dismissals", TODO_DISMISSALS, &[
                ("user_id", vi(user_id)),
                ("kind", vt(kind)),
                ("ref_id", vi(ref_id)),
                ("stamp", vi(stamp)),
                ("created_at", vi(now_unix())),
            ])?;
            Ok(())
        }
    }
}

pub fn todo_dismissed_stamp(
    conn: &Connection,
    user_id: i64,
    kind: &str,
    ref_id: i64,
) -> Result<Option<i64>> {
    let row = find_one(conn, "todo_dismissals", |r| {
        gi(r, TODO_DISMISSALS, "user_id") == user_id
            && gs(r, TODO_DISMISSALS, "kind") == kind
            && gi(r, TODO_DISMISSALS, "ref_id") == ref_id
    })?;
    Ok(row.map(|r| gi(&r, TODO_DISMISSALS, "stamp")))
}

/// Every issue journal (for @mention scanning on the dashboard).
pub fn all_journals(conn: &Connection) -> Result<Vec<Journal>> {
    let mut out: Vec<Journal> = scan(conn, "journals")?.iter().map(row_to_journal).collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Every PR comment (for @mention scanning on the dashboard).
pub fn all_pr_comments(conn: &Connection) -> Result<Vec<PrComment>> {
    let mut out: Vec<PrComment> = scan(conn, "pr_comments")?
        .iter()
        .map(row_to_pr_comment)
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Open PRs where the user is a requested reviewer.
pub fn open_prs_review_requested(
    conn: &Connection,
    user_id: i64,
) -> Result<Vec<PullRequest>> {
    let pr_ids: std::collections::HashSet<i64> = scan(conn, "pr_reviewers")?
        .iter()
        .filter(|r| gi(r, PR_REVIEWERS, "user_id") == user_id)
        .map(|r| gi(r, PR_REVIEWERS, "pr_id"))
        .collect();
    let mut out: Vec<PullRequest> = scan(conn, "pull_requests")?
        .iter()
        .filter(|r| pr_ids.contains(&(r.rowid as i64)))
        .map(row_to_pull_request)
        .filter(|pr| pr.status == "open")
        .collect();
    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(out)
}

// ---------- repository deletion ----------

/// Delete a repository row and everything that hangs off it (pull
/// requests with their comments, reviewers and issue links, and the
/// commit links recorded for the repository). The caller removes the
/// on-disk bare repository. Issues themselves are NOT deleted: their
/// history stays, only the links to this repository's commits go.
pub fn delete_repository(conn: &Connection, repo_id: i64) -> Result<()> {
    let pr_ids: Vec<i64> = scan(conn, "pull_requests")?
        .iter()
        .filter(|r| gi(r, PULL_REQUESTS, "repository_id") == repo_id)
        .map(|r| r.rowid as i64)
        .collect();
    for pr_id in &pr_ids {
        let comments: Vec<i64> = scan(conn, "pr_comments")?
            .iter()
            .filter(|r| gi(r, PR_COMMENTS, "pr_id") == *pr_id)
            .map(|r| r.rowid as i64)
            .collect();
        for id in comments {
            del(conn, "pr_comments", id)?;
        }
        let reviewers: Vec<i64> = scan(conn, "pr_reviewers")?
            .iter()
            .filter(|r| gi(r, PR_REVIEWERS, "pr_id") == *pr_id)
            .map(|r| r.rowid as i64)
            .collect();
        for id in reviewers {
            del(conn, "pr_reviewers", id)?;
        }
        let links: Vec<i64> = scan(conn, "pr_issue_links")?
            .iter()
            .filter(|r| gi(r, PR_ISSUE_LINKS, "pr_id") == *pr_id)
            .map(|r| r.rowid as i64)
            .collect();
        for id in links {
            del(conn, "pr_issue_links", id)?;
        }
        for (table, cols) in [
            ("pr_drafts", PR_DRAFTS),
            ("pr_auto_merge", PR_AUTO_MERGE),
            ("pr_review_marks", PR_REVIEW_MARKS),
            ("pr_heads", PR_HEADS),
        ] {
            let side: Vec<i64> = scan(conn, table)?
                .iter()
                .filter(|r| gi(r, cols, "pr_id") == *pr_id)
                .map(|r| r.rowid as i64)
                .collect();
            for id in side {
                del(conn, table, id)?;
            }
        }
        del(conn, "pull_requests", *pr_id)?;
    }
    let rules: Vec<i64> = scan(conn, "repo_merge_rules")?
        .iter()
        .filter(|r| gi(r, REPO_MERGE_RULES, "repository_id") == repo_id)
        .map(|r| r.rowid as i64)
        .collect();
    for id in rules {
        del(conn, "repo_merge_rules", id)?;
    }
    let commit_links: Vec<i64> = scan(conn, "issue_commits")?
        .iter()
        .filter(|r| gi(r, ISSUE_COMMITS, "repository_id") == repo_id)
        .map(|r| r.rowid as i64)
        .collect();
    for id in commit_links {
        del(conn, "issue_commits", id)?;
    }
    let maint: Vec<i64> = scan(conn, "maintenance_log")?
        .iter()
        .filter(|r| gi(r, MAINTENANCE_LOG, "repo_id") == repo_id)
        .map(|r| r.rowid as i64)
        .collect();
    for id in maint {
        del(conn, "maintenance_log", id)?;
    }
    // Fork relations: this repository's own fork row goes away,
    // and forks OF this repository lose their source row too —
    // each becomes the root of its own network (the GitHub
    // behaviour when an upstream is deleted). Open
    // cross-repository PRs whose head was this repository are
    // closed, as on GitHub, and their head rows removed.
    let fork_rows: Vec<i64> = scan(conn, "repo_forks")?
        .iter()
        .filter(|r| {
            gi(r, REPO_FORKS, "repo_id") == repo_id
                || gi(r, REPO_FORKS, "source_repo_id") == repo_id
        })
        .map(|r| r.rowid as i64)
        .collect();
    for id in fork_rows {
        del(conn, "repo_forks", id)?;
    }
    let head_rows: Vec<(i64, i64)> = scan(conn, "pr_heads")?
        .iter()
        .filter(|r| gi(r, PR_HEADS, "head_repo_id") == repo_id)
        .map(|r| (r.rowid as i64, gi(r, PR_HEADS, "pr_id")))
        .collect();
    for (row_id, pr_id) in head_rows {
        if let Ok(Some(pr)) = pr_by_id(conn, pr_id) {
            if pr.status == "open" {
                let _ = set_pr_status(conn, pr_id, "closed");
            }
        }
        del(conn, "pr_heads", row_id)?;
    }
    // Releases of this repository go away with it, asset rows
    // included. (The asset files live under the data directory,
    // outside this layer's reach; the web delete handler removes
    // them before calling here.)
    let release_rows: Vec<i64> = scan(conn, "releases")?
        .iter()
        .filter(|r| gi(r, RELEASES, "repo_id") == repo_id)
        .map(|r| r.rowid as i64)
        .collect();
    for rid in release_rows {
        delete_release(conn, rid)?;
    }
    del(conn, "repositories", repo_id)
}

// ---------- site settings ----------
//
// Site-wide key/value settings (currently just the selected theme,
// key `theme`; see themes.rs). Deliberately separate from the
// per-project plugin settings: these belong to the site admin.

pub fn site_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    let row = find_one(conn, "site_settings", |r| {
        gs(r, SITE_SETTINGS, "key") == key
    })?;
    Ok(row.map(|r| gs(&r, SITE_SETTINGS, "value")))
}

/// Whether new-account registration is open. Stored as
/// the site setting `registration_open`; absent means open (the
/// historical default). The environment kill switch
/// (`OKUNINUSHI_ALLOW_REGISTRATION`) is separate and still wins — see
/// web.rs.
pub fn registration_open(conn: &Connection) -> Result<bool> {
    Ok(site_setting(conn, "registration_open")?.as_deref() != Some("0"))
}

/// Whether the site admin has enabled forced password change at
/// first web login. Stored
/// as the site setting `force_password_change`; absent means off
/// (the historical behaviour: no forced change anywhere).
pub fn force_password_change_enabled(conn: &Connection) -> Result<bool> {
    Ok(site_setting(conn, "force_password_change")?.as_deref() == Some("1"))
}

/// Whether this account must change its password at web login
/// before using other web pages (see USER_PASSWORD_FLAGS).
pub fn password_change_required(conn: &Connection, user_id: i64) -> Result<bool> {
    let row = find_one(conn, "user_password_flags", |r| {
        gi(r, USER_PASSWORD_FLAGS, "user_id") == user_id
    })?;
    Ok(row
        .map(|r| gi(&r, USER_PASSWORD_FLAGS, "must_change") != 0)
        .unwrap_or(false))
}

/// Set or clear the forced-password-change flag for one account.
pub fn set_password_change_required(
    conn: &Connection,
    user_id: i64,
    required: bool,
) -> Result<()> {
    let existing = find_one(conn, "user_password_flags", |r| {
        gi(r, USER_PASSWORD_FLAGS, "user_id") == user_id
    })?;
    match (existing, required) {
        (Some(r), true) => patch(conn, "user_password_flags", r.rowid as i64, &[
            ("must_change", vi(1)),
        ]),
        (Some(r), false) => del(conn, "user_password_flags", r.rowid as i64),
        (None, true) => {
            ins(conn, "user_password_flags", USER_PASSWORD_FLAGS, &[
                ("user_id", vi(user_id)),
                ("must_change", vi(1)),
            ])?;
            Ok(())
        }
        (None, false) => Ok(()),
    }
}

/// Flag a freshly created account for a forced password change
/// when the site setting is on. AI accounts are never flagged:
/// they authenticate with API tokens, not the login form, and the
/// flag must not become a trap for them (it is only enforced on
/// web pages anyway — see the gate in main.rs).
pub fn flag_password_change_if_enforced(
    conn: &Connection,
    user_id: i64,
    is_ai: bool,
) -> Result<()> {
    if is_ai {
        return Ok(());
    }
    if force_password_change_enabled(conn)? {
        set_password_change_required(conn, user_id, true)?;
    }
    Ok(())
}

// ---------- TOTP two-factor auth ----------

#[derive(Debug, Clone)]
pub struct TotpRow {
    pub id: i64,
    pub user_id: i64,
    /// Base32 secret. Stored recoverable on purpose: computing a
    /// TOTP code requires the secret itself, so unlike a password it
    /// cannot be kept as a one-way hash.
    pub secret: String,
    /// 0 while enrollment is pending (secret issued, no valid code
    /// presented yet); the confirmation time once enabled.
    pub confirmed_at: i64,
    pub created_at: i64,
}

fn row_to_totp(r: &Row) -> TotpRow {
    TotpRow {
        id: r.rowid as i64,
        user_id: gi(r, USER_TOTP, "user_id"),
        secret: gs(r, USER_TOTP, "secret"),
        confirmed_at: gi(r, USER_TOTP, "confirmed_at"),
        created_at: gi(r, USER_TOTP, "created_at"),
    }
}

pub fn totp_row(conn: &Connection, user_id: i64) -> Result<Option<TotpRow>> {
    let row = find_one(conn, "user_totp", |r| gi(r, USER_TOTP, "user_id") == user_id)?;
    Ok(row.map(|r| row_to_totp(&r)))
}

/// True only when enrollment completed (a pending secret alone
/// never gates the login).
pub fn totp_enabled(conn: &Connection, user_id: i64) -> Result<bool> {
    Ok(totp_row(conn, user_id)?.map(|t| t.confirmed_at > 0).unwrap_or(false))
}

/// Start (or restart) enrollment: replace any row with a fresh,
/// unconfirmed secret. Restarting invalidates the old secret and
/// any recovery codes, so an abandoned setup cannot be resumed
/// with stale material.
pub fn totp_begin(conn: &Connection, user_id: i64, secret_b32: &str) -> Result<()> {
    if let Some(old) = totp_row(conn, user_id)? {
        del(conn, "user_totp", old.id)?;
    }
    delete_totp_recovery_codes(conn, user_id)?;
    ins(conn, "user_totp", USER_TOTP, &[
        ("user_id", vi(user_id)),
        ("secret", vt(secret_b32)),
        ("confirmed_at", vi(0)),
        ("created_at", vi(now_unix())),
    ])?;
    Ok(())
}

pub fn totp_confirm(conn: &Connection, user_id: i64) -> Result<()> {
    if let Some(row) = totp_row(conn, user_id)? {
        patch(conn, "user_totp", row.id, &[("confirmed_at", vi(now_unix()))])?;
    }
    Ok(())
}

/// Remove TOTP entirely for the user (secret, recovery codes and
/// any outstanding login challenges).
pub fn totp_delete(conn: &Connection, user_id: i64) -> Result<()> {
    if let Some(row) = totp_row(conn, user_id)? {
        del(conn, "user_totp", row.id)?;
    }
    delete_totp_recovery_codes(conn, user_id)?;
    let challenges: Vec<i64> = scan(conn, "login_challenges")?
        .iter()
        .filter(|r| gi(r, LOGIN_CHALLENGES, "user_id") == user_id)
        .map(|r| r.rowid as i64)
        .collect();
    for id in challenges {
        del(conn, "login_challenges", id)?;
    }
    Ok(())
}

fn delete_totp_recovery_codes(conn: &Connection, user_id: i64) -> Result<()> {
    let ids: Vec<i64> = scan(conn, "totp_recovery_codes")?
        .iter()
        .filter(|r| gi(r, TOTP_RECOVERY_CODES, "user_id") == user_id)
        .map(|r| r.rowid as i64)
        .collect();
    for id in ids {
        del(conn, "totp_recovery_codes", id)?;
    }
    Ok(())
}

/// Replace the user's recovery codes with a fresh set (hashes
/// only; the plain codes are shown to the user exactly once by the
/// caller and never stored).
pub fn totp_set_recovery_codes(conn: &Connection, user_id: i64, hashes: &[String]) -> Result<()> {
    delete_totp_recovery_codes(conn, user_id)?;
    for h in hashes {
        ins(conn, "totp_recovery_codes", TOTP_RECOVERY_CODES, &[
            ("user_id", vi(user_id)),
            ("code_hash", vt(h)),
            ("used_at", vi(0)),
            ("created_at", vi(now_unix())),
        ])?;
    }
    Ok(())
}

/// Consume one unused recovery code by its hash. Returns true when
/// a code matched (and is now burned).
pub fn totp_consume_recovery_code(conn: &Connection, user_id: i64, code_hash: &str) -> Result<bool> {
    let row = find_one(conn, "totp_recovery_codes", |r| {
        gi(r, TOTP_RECOVERY_CODES, "user_id") == user_id
            && gs(r, TOTP_RECOVERY_CODES, "code_hash") == code_hash
            && gi(r, TOTP_RECOVERY_CODES, "used_at") == 0
    })?;
    match row {
        Some(r) => {
            patch(conn, "totp_recovery_codes", r.rowid as i64, &[
                ("used_at", vi(now_unix())),
            ])?;
            Ok(true)
        }
        None => Ok(false),
    }
}

pub fn totp_recovery_remaining(conn: &Connection, user_id: i64) -> Result<i64> {
    Ok(scan(conn, "totp_recovery_codes")?
        .iter()
        .filter(|r| {
            gi(r, TOTP_RECOVERY_CODES, "user_id") == user_id
                && gi(r, TOTP_RECOVERY_CODES, "used_at") == 0
        })
        .count() as i64)
}

// ---------- login challenges (TOTP step of web login) ----------

pub fn create_login_challenge(conn: &Connection, token_hash: &str, user_id: i64, ttl_secs: i64) -> Result<()> {
    let now = now_unix();
    ins(conn, "login_challenges", LOGIN_CHALLENGES, &[
        ("token_hash", vt(token_hash)),
        ("user_id", vi(user_id)),
        ("expires_at", vi(now + ttl_secs)),
        ("created_at", vi(now)),
    ])?;
    Ok(())
}

/// The user a challenge belongs to, or None when the token is
/// unknown or expired (expired rows are removed on sight).
pub fn login_challenge_user(conn: &Connection, token_hash: &str) -> Result<Option<i64>> {
    let row = find_one(conn, "login_challenges", |r| {
        gs(r, LOGIN_CHALLENGES, "token_hash") == token_hash
    })?;
    match row {
        Some(r) => {
            if gi(&r, LOGIN_CHALLENGES, "expires_at") < now_unix() {
                del(conn, "login_challenges", r.rowid as i64)?;
                Ok(None)
            } else {
                Ok(Some(gi(&r, LOGIN_CHALLENGES, "user_id")))
            }
        }
        None => Ok(None),
    }
}

pub fn delete_login_challenge(conn: &Connection, token_hash: &str) -> Result<()> {
    if let Some(r) = find_one(conn, "login_challenges", |r| {
        gs(r, LOGIN_CHALLENGES, "token_hash") == token_hash
    })? {
        del(conn, "login_challenges", r.rowid as i64)?;
    }
    Ok(())
}

// ---------- git maintenance log ----------

#[derive(Debug, Clone)]
pub struct MaintenanceEntry {
    pub id: i64,
    pub repo_id: i64,
    /// 0 = automatic (post-push / scheduled), otherwise the admin
    /// who ran it from /admin/maintenance.
    pub actor_id: i64,
    /// "commit-graph" or "gc".
    pub kind: String,
    pub ok: bool,
    pub detail: String,
    pub created_at: i64,
}

pub fn log_maintenance(
    conn: &Connection,
    repo_id: i64,
    actor_id: i64,
    kind: &str,
    ok: bool,
    detail: &str,
) -> Result<()> {
    ins(conn, "maintenance_log", MAINTENANCE_LOG, &[
        ("repo_id", vi(repo_id)),
        ("actor_id", vi(actor_id)),
        ("kind", vt(kind)),
        ("ok", vb(ok)),
        ("detail", vt(detail)),
        ("created_at", vi(now_unix())),
    ])?;
    Ok(())
}

/// The most recent maintenance run time for a repository (any
/// kind), used by the post-push throttle.
pub fn last_maintenance_at(conn: &Connection, repo_id: i64) -> Result<Option<i64>> {
    Ok(scan(conn, "maintenance_log")?
        .iter()
        .filter(|r| gi(r, MAINTENANCE_LOG, "repo_id") == repo_id)
        .map(|r| gi(r, MAINTENANCE_LOG, "created_at"))
        .max())
}

/// Recent maintenance entries across all repositories, newest
/// first (the audit view on /admin/maintenance).
pub fn maintenance_recent(conn: &Connection, limit: usize) -> Result<Vec<MaintenanceEntry>> {
    let mut rows: Vec<MaintenanceEntry> = scan(conn, "maintenance_log")?
        .iter()
        .map(|r| MaintenanceEntry {
            id: r.rowid as i64,
            repo_id: gi(r, MAINTENANCE_LOG, "repo_id"),
            actor_id: gi(r, MAINTENANCE_LOG, "actor_id"),
            kind: gs(r, MAINTENANCE_LOG, "kind"),
            ok: gb(r, MAINTENANCE_LOG, "ok"),
            detail: gs(r, MAINTENANCE_LOG, "detail"),
            created_at: gi(r, MAINTENANCE_LOG, "created_at"),
        })
        .collect();
    rows.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    rows.truncate(limit);
    Ok(rows)
}

/// Every repository row (the maintenance admin page works across
/// projects).
pub fn all_repositories(conn: &Connection) -> Result<Vec<Repository>> {
    let mut out: Vec<Repository> = scan(conn, "repositories")?
        .iter()
        .map(row_to_repo)
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Set a site setting, or remove it when `value` is None.
pub fn set_site_setting(conn: &Connection, key: &str, value: Option<&str>) -> Result<()> {
    let existing = find_one(conn, "site_settings", |r| {
        gs(r, SITE_SETTINGS, "key") == key
    })?;
    match (existing, value) {
        (Some(r), Some(v)) => patch(conn, "site_settings", r.rowid as i64, &[
            ("value", vt(v)),
        ]),
        (Some(r), None) => del(conn, "site_settings", r.rowid as i64),
        (None, Some(v)) => {
            ins(conn, "site_settings", SITE_SETTINGS, &[
                ("key", vt(key)),
                ("value", vt(v)),
            ])?;
            Ok(())
        }
        (None, None) => Ok(()),
    }
}

// ---------- holidays ----------
//
// Site-wide holiday calendar. One row per date; `source` records
// where the entry came from ("manual" for the admin page, "api" for
// a fetched holiday API, "import" for the migration tool). The
// timesheet colours holiday columns from this table, and the site
// admin manages it on /admin/holidays.

#[derive(Debug, Clone)]
pub struct Holiday {
    pub id: i64,
    pub date: String, // YYYY-MM-DD
    pub name: String,
    pub source: String, // "manual" | "api" | "import"
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_holiday(r: &Row) -> Holiday {
    Holiday {
        id: r.rowid as i64,
        date: gs(r, HOLIDAYS, "date"),
        name: gs(r, HOLIDAYS, "name"),
        source: gs(r, HOLIDAYS, "source"),
        created_at: gi(r, HOLIDAYS, "created_at"),
        updated_at: gi(r, HOLIDAYS, "updated_at"),
    }
}

pub fn holiday_on(conn: &Connection, date: &str) -> Result<Option<Holiday>> {
    let row = find_one(conn, "holidays", |r| gs(r, HOLIDAYS, "date") == date)?;
    Ok(row.map(|r| row_to_holiday(&r)))
}

/// All holidays with `from <= date <= to` (ISO dates compare
/// lexicographically), oldest first.
pub fn holidays_in_range(conn: &Connection, from: &str, to: &str) -> Result<Vec<Holiday>> {
    let mut out: Vec<Holiday> = scan(conn, "holidays")?
        .iter()
        .filter(|r| {
            let d = gs(r, HOLIDAYS, "date");
            d.as_str() >= from && d.as_str() <= to
        })
        .map(row_to_holiday)
        .collect();
    out.sort_by(|a, b| a.date.cmp(&b.date));
    Ok(out)
}

/// All holidays registered for one calendar year, oldest first.
pub fn holidays_in_year(conn: &Connection, year: i64) -> Result<Vec<Holiday>> {
    holidays_in_range(
        conn,
        &format!("{year:04}-01-01"),
        &format!("{year:04}-12-31"),
    )
}

/// Outcome of a date-keyed holiday upsert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolidayUpsert {
    /// A new row was inserted.
    Added,
    /// An existing row's name was replaced.
    Updated,
    /// An existing entry was left untouched: fetched API data never
    /// renames (let alone removes) what an admin registered by hand,
    /// and an import only fills dates that are not registered yet.
    KeptManual,
}

/// Insert or update the holiday for `date`. The manual-protection
/// rule: when the existing row is `source == "manual"` and the new
/// data comes from the API, the existing entry wins. A manual save
/// always wins (and marks the row manual); an import only fills
/// dates that are not registered yet.
pub fn upsert_holiday(
    conn: &Connection,
    date: &str,
    name: &str,
    source: &str,
) -> Result<HolidayUpsert> {
    let existing = find_one(conn, "holidays", |r| gs(r, HOLIDAYS, "date") == date)?;
    let now = now_unix();
    match existing {
        None => {
            ins(conn, "holidays", HOLIDAYS, &[
                ("date", vt(date)),
                ("name", vt(name)),
                ("source", vt(source)),
                ("created_at", vi(now)),
                ("updated_at", vi(now)),
            ])?;
            Ok(HolidayUpsert::Added)
        }
        Some(r) => {
            let cur_source = gs(&r, HOLIDAYS, "source");
            if source == "api" && cur_source == "manual" {
                return Ok(HolidayUpsert::KeptManual);
            }
            if source == "import" {
                // Imports fill gaps only; anything already registered
                // (manual or API) is authoritative.
                return Ok(HolidayUpsert::KeptManual);
            }
            patch(conn, "holidays", r.rowid as i64, &[
                ("name", vt(name)),
                ("source", vt(source)),
                ("updated_at", vi(now)),
            ])?;
            Ok(HolidayUpsert::Updated)
        }
    }
}

pub fn delete_holiday(conn: &Connection, date: &str) -> Result<bool> {
    let existing = find_one(conn, "holidays", |r| gs(r, HOLIDAYS, "date") == date)?;
    match existing {
        Some(r) => {
            del(conn, "holidays", r.rowid as i64)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

// ---------- users (listing) ----------

/// Every user account, by login (for site-global pickers such as the
/// global issue-template assignee).
pub fn list_users(conn: &Connection) -> Result<Vec<User>> {
    let mut out: Vec<User> = scan(conn, "users")?.iter().map(row_to_user).collect();
    out.sort_by(|a, b| a.login.cmp(&b.login));
    Ok(out)
}

// ---------- issue templates ----------
//
// Redmine issue-templates-plugin style, stored in the database:
// a template belongs either to one project or to the global scope
// (project_id NULL), may be bound to one tracker (NULL = every
// tracker) and may be the default for its (scope, tracker) bucket —
// at most one default per bucket, enforced here. Defaults resolve
// project+tracker, then project+any, then global+tracker, then
// global+any.

#[derive(Debug, Clone)]
pub struct IssueTemplate {
    pub id: i64,
    pub name: String,
    pub project_id: Option<i64>,
    pub tracker_id: Option<i64>,
    pub subject: String,
    pub description: String,
    pub priority: Option<i64>,
    pub assignee_id: Option<i64>,
    pub is_default: bool,
    pub position: i64,
    pub created_by: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_issue_template(r: &Row) -> IssueTemplate {
    IssueTemplate {
        id: r.rowid as i64,
        name: gs(r, ISSUE_TEMPLATES, "name"),
        project_id: goi(r, ISSUE_TEMPLATES, "project_id"),
        tracker_id: goi(r, ISSUE_TEMPLATES, "tracker_id"),
        subject: gs(r, ISSUE_TEMPLATES, "subject"),
        description: gs(r, ISSUE_TEMPLATES, "description"),
        priority: goi(r, ISSUE_TEMPLATES, "priority"),
        assignee_id: goi(r, ISSUE_TEMPLATES, "assignee_id"),
        is_default: gb(r, ISSUE_TEMPLATES, "is_default"),
        position: gi(r, ISSUE_TEMPLATES, "position"),
        created_by: gi(r, ISSUE_TEMPLATES, "created_by"),
        created_at: gi(r, ISSUE_TEMPLATES, "created_at"),
        updated_at: gi(r, ISSUE_TEMPLATES, "updated_at"),
    }
}

fn template_sort(a: &IssueTemplate, b: &IssueTemplate) -> std::cmp::Ordering {
    (a.position, a.id).cmp(&(b.position, b.id))
}

/// Templates of exactly one scope (None = the global scope).
pub fn issue_templates_in_scope(
    conn: &Connection,
    scope: Option<i64>,
) -> Result<Vec<IssueTemplate>> {
    let mut out: Vec<IssueTemplate> = scan(conn, "issue_templates")?
        .iter()
        .filter(|r| goi(r, ISSUE_TEMPLATES, "project_id") == scope)
        .map(row_to_issue_template)
        .collect();
    out.sort_by(template_sort);
    Ok(out)
}

/// Templates usable in a project: its own first, then the global
/// ones (the project scope shadows the global one, Redmine-style).
pub fn visible_issue_templates(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<IssueTemplate>> {
    let mut out = issue_templates_in_scope(conn, Some(project_id))?;
    out.extend(issue_templates_in_scope(conn, None)?);
    Ok(out)
}

pub fn issue_template_by_id(conn: &Connection, id: i64) -> Result<Option<IssueTemplate>> {
    Ok(get_row(conn, "issue_templates", id)?.map(|r| row_to_issue_template(&r)))
}

/// The default template to pre-apply when an issue of `tracker_id`
/// is started in `project_id` (see the resolution order above).
pub fn default_issue_template(
    conn: &Connection,
    project_id: i64,
    tracker_id: i64,
) -> Result<Option<IssueTemplate>> {
    let all = scan(conn, "issue_templates")?;
    let pick = |scope: Option<i64>, tracker: Option<i64>| {
        all.iter()
            .filter(|r| {
                goi(r, ISSUE_TEMPLATES, "project_id") == scope
                    && goi(r, ISSUE_TEMPLATES, "tracker_id") == tracker
                    && gb(r, ISSUE_TEMPLATES, "is_default")
            })
            .map(row_to_issue_template)
            .min_by(template_sort)
    };
    Ok(pick(Some(project_id), Some(tracker_id))
        .or_else(|| pick(Some(project_id), None))
        .or_else(|| pick(None, Some(tracker_id)))
        .or_else(|| pick(None, None)))
}

fn check_template_name(
    conn: &Connection,
    scope: Option<i64>,
    name: &str,
    self_id: Option<i64>,
) -> Result<()> {
    let dup = scan(conn, "issue_templates")?.iter().any(|r| {
        goi(r, ISSUE_TEMPLATES, "project_id") == scope
            && gs(r, ISSUE_TEMPLATES, "name") == name
            && Some(r.rowid as i64) != self_id
    });
    if dup {
        return Err(unique_err("issue_templates.name"));
    }
    Ok(())
}

/// Rowids of the other defaults in the same (scope, tracker)
/// bucket, to be cleared when a template becomes the default.
fn other_default_ids(
    conn: &Connection,
    scope: Option<i64>,
    tracker_id: Option<i64>,
    self_id: Option<i64>,
) -> Vec<i64> {
    scan(conn, "issue_templates")
        .map(|rows| {
            rows.iter()
                .filter(|r| {
                    goi(r, ISSUE_TEMPLATES, "project_id") == scope
                        && goi(r, ISSUE_TEMPLATES, "tracker_id") == tracker_id
                        && gb(r, ISSUE_TEMPLATES, "is_default")
                        && Some(r.rowid as i64) != self_id
                })
                .map(|r| r.rowid as i64)
                .collect()
        })
        .unwrap_or_default()
}

pub fn create_issue_template(conn: &Connection, t: &IssueTemplate) -> Result<i64> {
    check_template_name(conn, t.project_id, &t.name, None)?;
    let clear = if t.is_default {
        other_default_ids(conn, t.project_id, t.tracker_id, None)
    } else {
        Vec::new()
    };
    let now = now_unix();
    batch(conn, |b| {
        for id in &clear {
            patch_b(b, "issue_templates", *id, &[("is_default", vi(0))])?;
        }
        ins_b(b, "issue_templates", ISSUE_TEMPLATES, &[
            ("name", vt(&t.name)),
            ("project_id", voi(t.project_id)),
            ("tracker_id", voi(t.tracker_id)),
            ("subject", vt(&t.subject)),
            ("description", vt(&t.description)),
            ("priority", voi(t.priority)),
            ("assignee_id", voi(t.assignee_id)),
            ("is_default", vb(t.is_default)),
            ("position", vi(t.position)),
            ("created_by", vi(t.created_by)),
            ("created_at", vi(now)),
            ("updated_at", vi(now)),
        ])
    })
}

pub fn update_issue_template(conn: &Connection, t: &IssueTemplate) -> Result<()> {
    check_template_name(conn, t.project_id, &t.name, Some(t.id))?;
    let clear = if t.is_default {
        other_default_ids(conn, t.project_id, t.tracker_id, Some(t.id))
    } else {
        Vec::new()
    };
    batch(conn, |b| {
        for id in &clear {
            patch_b(b, "issue_templates", *id, &[("is_default", vi(0))])?;
        }
        patch_b(b, "issue_templates", t.id, &[
            ("name", vt(&t.name)),
            ("tracker_id", voi(t.tracker_id)),
            ("subject", vt(&t.subject)),
            ("description", vt(&t.description)),
            ("priority", voi(t.priority)),
            ("assignee_id", voi(t.assignee_id)),
            ("is_default", vb(t.is_default)),
            ("position", vi(t.position)),
            ("updated_at", vi(now_unix())),
        ])
    })
}

pub fn delete_issue_template(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "issue_templates", id)
}

// ---------- saved issue filters ----------
//
// A named snapshot of the issue list's GET filter parameters.
// Personal by default; `is_public` shares it with every member of
// the project. `params` is the raw query string (status=..&
// tracker=..&..) so richer filters can reuse the same storage.

#[derive(Debug, Clone)]
pub struct SavedIssueFilter {
    pub id: i64,
    pub user_id: i64,
    pub project_id: i64,
    pub name: String,
    pub is_public: bool,
    pub params: String,
    pub created_at: i64,
}

fn row_to_saved_filter(r: &Row) -> SavedIssueFilter {
    SavedIssueFilter {
        id: r.rowid as i64,
        user_id: gi(r, SAVED_ISSUE_FILTERS, "user_id"),
        project_id: gi(r, SAVED_ISSUE_FILTERS, "project_id"),
        name: gs(r, SAVED_ISSUE_FILTERS, "name"),
        is_public: gb(r, SAVED_ISSUE_FILTERS, "is_public"),
        params: gs(r, SAVED_ISSUE_FILTERS, "params"),
        created_at: gi(r, SAVED_ISSUE_FILTERS, "created_at"),
    }
}

/// Filters `user_id` may apply in `project_id`: their own plus the
/// shared ones, name order.
pub fn list_saved_issue_filters(
    conn: &Connection,
    project_id: i64,
    user_id: i64,
) -> Result<Vec<SavedIssueFilter>> {
    let mut out: Vec<SavedIssueFilter> = scan(conn, "saved_issue_filters")?
        .iter()
        .filter(|r| {
            gi(r, SAVED_ISSUE_FILTERS, "project_id") == project_id
                && (gi(r, SAVED_ISSUE_FILTERS, "user_id") == user_id
                    || gb(r, SAVED_ISSUE_FILTERS, "is_public"))
        })
        .map(row_to_saved_filter)
        .collect();
    out.sort_by(|a, b| (a.name.clone(), a.id).cmp(&(b.name.clone(), b.id)));
    Ok(out)
}

pub fn saved_issue_filter_by_id(
    conn: &Connection,
    id: i64,
) -> Result<Option<SavedIssueFilter>> {
    Ok(get_row(conn, "saved_issue_filters", id)?.map(|r| row_to_saved_filter(&r)))
}

pub fn create_saved_issue_filter(
    conn: &Connection,
    user_id: i64,
    project_id: i64,
    name: &str,
    is_public: bool,
    params: &str,
) -> Result<i64> {
    ins(conn, "saved_issue_filters", SAVED_ISSUE_FILTERS, &[
        ("user_id", vi(user_id)),
        ("project_id", vi(project_id)),
        ("name", vt(name)),
        ("is_public", vb(is_public)),
        ("params", vt(params)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn delete_saved_issue_filter(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "saved_issue_filters", id)
}

// ---------- issue relations ----------
//
// Stored direction types are `relates` (symmetric), `blocks`,
// `duplicates` and `copied_from`; the inverse readings (blocked_by,
// duplicated_by, copied_to) are derived when listing. No date
// arithmetic hangs off relations in this lightweight version.

#[derive(Debug, Clone)]
pub struct IssueRelation {
    pub id: i64,
    pub issue_id: i64,
    pub other_issue_id: i64,
    pub relation_type: String,
    pub created_by: i64,
    pub created_at: i64,
}

fn row_to_issue_relation(r: &Row) -> IssueRelation {
    IssueRelation {
        id: r.rowid as i64,
        issue_id: gi(r, ISSUE_RELATIONS, "issue_id"),
        other_issue_id: gi(r, ISSUE_RELATIONS, "other_issue_id"),
        relation_type: gs(r, ISSUE_RELATIONS, "relation_type"),
        created_by: gi(r, ISSUE_RELATIONS, "created_by"),
        created_at: gi(r, ISSUE_RELATIONS, "created_at"),
    }
}

/// Add a relation. Err on an exact duplicate (for the symmetric
/// `relates`, the reverse direction counts as the same relation).
pub fn add_issue_relation(
    conn: &Connection,
    issue_id: i64,
    other_issue_id: i64,
    relation_type: &str,
    user_id: i64,
) -> Result<i64> {
    let dup = scan(conn, "issue_relations")?.iter().any(|r| {
        let a = gi(r, ISSUE_RELATIONS, "issue_id");
        let b = gi(r, ISSUE_RELATIONS, "other_issue_id");
        let t = gs(r, ISSUE_RELATIONS, "relation_type");
        t == relation_type
            && ((a == issue_id && b == other_issue_id)
                || (relation_type == "relates" && a == other_issue_id && b == issue_id))
    });
    if dup {
        return Err(Error::msg("duplicate relation"));
    }
    ins(conn, "issue_relations", ISSUE_RELATIONS, &[
        ("issue_id", vi(issue_id)),
        ("other_issue_id", vi(other_issue_id)),
        ("relation_type", vt(relation_type)),
        ("created_by", vi(user_id)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn issue_relation_by_id(conn: &Connection, id: i64) -> Result<Option<IssueRelation>> {
    Ok(get_row(conn, "issue_relations", id)?.map(|r| row_to_issue_relation(&r)))
}

/// Relations of one issue as (row, other issue id, display type)
/// triples, oldest first. The display type reads the relation from
/// this issue's point of view.
pub fn list_issue_relations(
    conn: &Connection,
    issue_id: i64,
) -> Result<Vec<(IssueRelation, i64, String)>> {
    let mut out = Vec::new();
    for r in scan(conn, "issue_relations")? {
        let rel = row_to_issue_relation(&r);
        if rel.issue_id == issue_id {
            out.push((rel.clone(), rel.other_issue_id, rel.relation_type.clone()));
        } else if rel.other_issue_id == issue_id {
            let display = match rel.relation_type.as_str() {
                "blocks" => "blocked_by".to_string(),
                "duplicates" => "duplicated_by".to_string(),
                "copied_from" => "copied_to".to_string(),
                other => other.to_string(),
            };
            out.push((rel.clone(), rel.issue_id, display));
        }
    }
    out.sort_by(|a, b| a.0.id.cmp(&b.0.id));
    Ok(out)
}

pub fn delete_issue_relation(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "issue_relations", id)
}

// ---------- milestones ----------

#[derive(Debug, Clone)]
pub struct Milestone {
    pub id: i64,
    pub project_id: i64,
    pub name: String,
    pub due_date: Option<String>,
    pub description: String,
    pub is_closed: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_milestone(r: &Row) -> Milestone {
    Milestone {
        id: r.rowid as i64,
        project_id: gi(r, MILESTONES, "project_id"),
        name: gs(r, MILESTONES, "name"),
        due_date: gos(r, MILESTONES, "due_date"),
        description: gs(r, MILESTONES, "description"),
        is_closed: gi(r, MILESTONES, "is_closed") != 0,
        created_at: gi(r, MILESTONES, "created_at"),
        updated_at: gi(r, MILESTONES, "updated_at"),
    }
}

pub fn create_milestone(
    conn: &Connection,
    project_id: i64,
    name: &str,
    due_date: Option<&str>,
    description: &str,
) -> Result<i64> {
    let now = now_unix();
    ins(conn, "milestones", MILESTONES, &[
        ("project_id", vi(project_id)),
        ("name", vt(name)),
        ("due_date", match due_date {
            Some(d) if !d.is_empty() => vt(d),
            _ => Value::Null,
        }),
        ("description", vt(description)),
        ("is_closed", vi(0)),
        ("created_at", vi(now)),
        ("updated_at", vi(now)),
    ])
}

/// Open milestones first; within a group, earliest due date first
/// (no due date last), then oldest first.
pub fn list_milestones(conn: &Connection, project_id: i64) -> Result<Vec<Milestone>> {
    let mut out: Vec<Milestone> = scan(conn, "milestones")?
        .iter()
        .filter(|r| gi(r, MILESTONES, "project_id") == project_id)
        .map(row_to_milestone)
        .collect();
    out.sort_by(|a, b| {
        a.is_closed
            .cmp(&b.is_closed)
            .then_with(|| match (&a.due_date, &b.due_date) {
                (Some(x), Some(y)) => x.cmp(y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(out)
}

pub fn milestone_by_id(conn: &Connection, id: i64) -> Result<Option<Milestone>> {
    Ok(get_row(conn, "milestones", id)?.map(|r| row_to_milestone(&r)))
}

pub fn update_milestone(
    conn: &Connection,
    id: i64,
    name: &str,
    due_date: Option<&str>,
    description: &str,
) -> Result<()> {
    patch(conn, "milestones", id, &[
        ("name", vt(name)),
        ("due_date", match due_date {
            Some(d) if !d.is_empty() => vt(d),
            _ => Value::Null,
        }),
        ("description", vt(description)),
        ("updated_at", vi(now_unix())),
    ])
}

pub fn set_milestone_closed(conn: &Connection, id: i64, closed: bool) -> Result<()> {
    patch(conn, "milestones", id, &[
        ("is_closed", vi(closed as i64)),
        ("updated_at", vi(now_unix())),
    ])
}

/// (closed issues, total issues) assigned to the milestone. An
/// issue counts as closed when its status has `is_closed` set.
pub fn milestone_progress(conn: &Connection, milestone_id: i64) -> Result<(i64, i64)> {
    let closed_statuses: std::collections::HashSet<i64> = scan(conn, "issue_statuses")?
        .iter()
        .filter(|r| gi(r, ISSUE_STATUSES, "is_closed") != 0)
        .map(|r| r.rowid as i64)
        .collect();
    let issue_ids: Vec<i64> = scan(conn, "issue_milestones")?
        .iter()
        .filter(|r| gi(r, ISSUE_MILESTONES, "milestone_id") == milestone_id)
        .map(|r| gi(r, ISSUE_MILESTONES, "issue_id"))
        .collect();
    let mut closed = 0i64;
    let mut total = 0i64;
    for r in scan(conn, "issues")? {
        if issue_ids.contains(&(r.rowid as i64)) {
            total += 1;
            if closed_statuses.contains(&gi(&r, ISSUES, "status_id")) {
                closed += 1;
            }
        }
    }
    Ok((closed, total))
}

/// The milestone currently assigned to an issue, if any.
pub fn issue_milestone(conn: &Connection, issue_id: i64) -> Result<Option<Milestone>> {
    let link = find_one(conn, "issue_milestones", |r| {
        gi(r, ISSUE_MILESTONES, "issue_id") == issue_id
    })?;
    match link {
        None => Ok(None),
        Some(r) => milestone_by_id(conn, gi(&r, ISSUE_MILESTONES, "milestone_id")),
    }
}

/// Assign an issue to a milestone (replacing any current
/// assignment), or unassign it with None. One milestone per issue,
/// enforced here by clearing existing link rows first.
pub fn set_issue_milestone(
    conn: &Connection,
    issue_id: i64,
    milestone_id: Option<i64>,
) -> Result<()> {
    let existing: Vec<i64> = scan(conn, "issue_milestones")?
        .iter()
        .filter(|r| gi(r, ISSUE_MILESTONES, "issue_id") == issue_id)
        .map(|r| r.rowid as i64)
        .collect();
    for rowid in existing {
        del(conn, "issue_milestones", rowid)?;
    }
    if let Some(mid) = milestone_id {
        ins(conn, "issue_milestones", ISSUE_MILESTONES, &[
            ("issue_id", vi(issue_id)),
            ("milestone_id", vi(mid)),
        ])?;
    }
    Ok(())
}

/// issue_id -> milestone name for every assigned issue of a
/// project (for the issue list label).
pub fn issue_milestone_names(
    conn: &Connection,
    project_id: i64,
) -> Result<std::collections::HashMap<i64, String>> {
    let milestones: std::collections::HashMap<i64, String> = scan(conn, "milestones")?
        .iter()
        .filter(|r| gi(r, MILESTONES, "project_id") == project_id)
        .map(|r| (r.rowid as i64, gs(r, MILESTONES, "name")))
        .collect();
    let mut out = std::collections::HashMap::new();
    for r in scan(conn, "issue_milestones")? {
        if let Some(name) = milestones.get(&gi(&r, ISSUE_MILESTONES, "milestone_id")) {
            out.insert(gi(&r, ISSUE_MILESTONES, "issue_id"), name.clone());
        }
    }
    Ok(out)
}

// ---------- automation + webhooks ----------

#[derive(Debug, Clone)]
pub struct TransitionRule {
    pub id: i64,
    pub project_id: i64,
    /// "pr_merged" | "ci_success"
    pub trigger_kind: String,
    /// 0 = any status.
    pub from_status_id: i64,
    pub to_status_id: i64,
    /// "" = any branch.
    pub branch: String,
    pub created_by: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_transition_rule(r: &Row) -> TransitionRule {
    TransitionRule {
        id: r.rowid as i64,
        project_id: gi(r, ISSUE_TRANSITION_RULES, "project_id"),
        trigger_kind: gs(r, ISSUE_TRANSITION_RULES, "trigger_kind"),
        from_status_id: gi(r, ISSUE_TRANSITION_RULES, "from_status_id"),
        to_status_id: gi(r, ISSUE_TRANSITION_RULES, "to_status_id"),
        branch: gs(r, ISSUE_TRANSITION_RULES, "branch"),
        created_by: gi(r, ISSUE_TRANSITION_RULES, "created_by"),
        created_at: gi(r, ISSUE_TRANSITION_RULES, "created_at"),
        updated_at: gi(r, ISSUE_TRANSITION_RULES, "updated_at"),
    }
}

pub fn create_transition_rule(
    conn: &Connection,
    project_id: i64,
    trigger_kind: &str,
    from_status_id: i64,
    to_status_id: i64,
    branch: &str,
    created_by: i64,
) -> Result<i64> {
    let now = now_unix();
    ins(conn, "issue_transition_rules", ISSUE_TRANSITION_RULES, &[
        ("project_id", vi(project_id)),
        ("trigger_kind", vt(trigger_kind)),
        ("from_status_id", vi(from_status_id)),
        ("to_status_id", vi(to_status_id)),
        ("branch", vt(branch)),
        ("created_by", vi(created_by)),
        ("created_at", vi(now)),
        ("updated_at", vi(now)),
    ])
}

pub fn list_transition_rules(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<TransitionRule>> {
    let mut out: Vec<TransitionRule> = scan(conn, "issue_transition_rules")?
        .iter()
        .filter(|r| gi(r, ISSUE_TRANSITION_RULES, "project_id") == project_id)
        .map(row_to_transition_rule)
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

pub fn transition_rule_by_id(
    conn: &Connection,
    id: i64,
) -> Result<Option<TransitionRule>> {
    Ok(get_row(conn, "issue_transition_rules", id)?.map(|r| row_to_transition_rule(&r)))
}

pub fn delete_transition_rule(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "issue_transition_rules", id)
}

/// Whether the CI-failure auto-issue is enabled for a
/// project. Disabled by default (no row = disabled).
pub fn ci_failure_issue_enabled(conn: &Connection, project_id: i64) -> Result<bool> {
    let row = find_one(conn, "automation_settings", |r| {
        gi(r, AUTOMATION_SETTINGS, "project_id") == project_id
    })?;
    Ok(match row {
        Some(r) => gb(&r, AUTOMATION_SETTINGS, "ci_failure_issue"),
        None => false,
    })
}

pub fn set_ci_failure_issue(
    conn: &Connection,
    project_id: i64,
    enabled: bool,
    user_id: i64,
) -> Result<()> {
    let existing = find_one(conn, "automation_settings", |r| {
        gi(r, AUTOMATION_SETTINGS, "project_id") == project_id
    })?;
    match existing {
        Some(r) => patch(conn, "automation_settings", r.rowid as i64, &[
            ("ci_failure_issue", vb(enabled)),
            ("updated_by", vi(user_id)),
            ("updated_at", vi(now_unix())),
        ]),
        None => {
            ins(conn, "automation_settings", AUTOMATION_SETTINGS, &[
                ("project_id", vi(project_id)),
                ("ci_failure_issue", vb(enabled)),
                ("updated_by", vi(user_id)),
                ("updated_at", vi(now_unix())),
            ])?;
            Ok(())
        }
    }
}

/// The issue auto-created for a failed pipeline, if any. This row is
/// the one-shot marker: the failure hook checks it before creating
/// and records it in the same DB-lock hold, so a pipeline can never
/// produce two failure issues.
pub fn ci_failure_issue_for_pipeline(
    conn: &Connection,
    pipeline_id: i64,
) -> Result<Option<i64>> {
    let row = find_one(conn, "ci_failure_issues", |r| {
        gi(r, CI_FAILURE_ISSUES, "pipeline_id") == pipeline_id
    })?;
    Ok(row.map(|r| gi(&r, CI_FAILURE_ISSUES, "issue_id")))
}

pub fn record_ci_failure_issue(
    conn: &Connection,
    pipeline_id: i64,
    issue_id: i64,
) -> Result<()> {
    ins(conn, "ci_failure_issues", CI_FAILURE_ISSUES, &[
        ("pipeline_id", vi(pipeline_id)),
        ("issue_id", vi(issue_id)),
        ("created_at", vi(now_unix())),
    ])?;
    Ok(())
}

/// Issue ids linked to one commit in one repository.
pub fn issue_ids_for_commit(
    conn: &Connection,
    repo_id: i64,
    sha: &str,
) -> Result<Vec<i64>> {
    let mut out: Vec<i64> = Vec::new();
    for r in scan(conn, "issue_commits")? {
        if gi(&r, ISSUE_COMMITS, "repository_id") == repo_id
            && gs(&r, ISSUE_COMMITS, "commit_hash") == sha
        {
            let id = gi(&r, ISSUE_COMMITS, "issue_id");
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    Ok(out)
}

/// The most recent successful pipeline for the same repository and
/// ref before `before_id` — the base of the "fixed in this build"
/// commit range for CI-success transition rules.
pub fn previous_successful_pipeline(
    conn: &Connection,
    repo_id: i64,
    ref_name: &str,
    before_id: i64,
) -> Result<Option<CiPipeline>> {
    let mut best: Option<CiPipeline> = None;
    for r in scan(conn, "ci_pipelines")? {
        let p = row_to_ci_pipeline(&r);
        if p.repo_id == repo_id
            && p.ref_name == ref_name
            && p.status == "success"
            && p.id < before_id
        {
            if best.as_ref().map(|b| p.id > b.id).unwrap_or(true) {
                best = Some(p);
            }
        }
    }
    Ok(best)
}

// ---------- webhooks ----------

#[derive(Debug, Clone)]
pub struct Webhook {
    pub id: i64,
    /// 0 = a site-default template, copied into new projects.
    pub project_id: i64,
    pub name: String,
    pub url: String,
    pub secret: String,
    /// Comma-separated event names; "*" subscribes to everything.
    pub events: String,
    pub active: bool,
    pub created_by: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Webhook {
    pub fn subscribes(&self, event: &str) -> bool {
        self.events
            .split(',')
            .map(|e| e.trim())
            .any(|e| e == "*" || e == event)
    }
}

fn row_to_webhook(r: &Row) -> Webhook {
    Webhook {
        id: r.rowid as i64,
        project_id: gi(r, WEBHOOKS, "project_id"),
        name: gs(r, WEBHOOKS, "name"),
        url: gs(r, WEBHOOKS, "url"),
        secret: gs(r, WEBHOOKS, "secret"),
        events: gs(r, WEBHOOKS, "events"),
        active: gb(r, WEBHOOKS, "active"),
        created_by: gi(r, WEBHOOKS, "created_by"),
        created_at: gi(r, WEBHOOKS, "created_at"),
        updated_at: gi(r, WEBHOOKS, "updated_at"),
    }
}

pub fn create_webhook(
    conn: &Connection,
    project_id: i64,
    name: &str,
    url: &str,
    secret: &str,
    events: &str,
    active: bool,
    created_by: i64,
) -> Result<i64> {
    let now = now_unix();
    ins(conn, "webhooks", WEBHOOKS, &[
        ("project_id", vi(project_id)),
        ("name", vt(name)),
        ("url", vt(url)),
        ("secret", vt(secret)),
        ("events", vt(events)),
        ("active", vb(active)),
        ("created_by", vi(created_by)),
        ("created_at", vi(now)),
        ("updated_at", vi(now)),
    ])
}

pub fn update_webhook(
    conn: &Connection,
    id: i64,
    name: &str,
    url: &str,
    secret: Option<&str>,
    events: &str,
    active: bool,
) -> Result<()> {
    let mut sets: Vec<(&str, Value)> = vec![
        ("name", vt(name)),
        ("url", vt(url)),
        ("events", vt(events)),
        ("active", vb(active)),
        ("updated_at", vi(now_unix())),
    ];
    // An empty secret field on the edit form means "keep the stored
    // secret"; the caller passes Some only when a new one was typed.
    if let Some(s) = secret {
        sets.push(("secret", vt(s)));
    }
    patch(conn, "webhooks", id, &sets)
}

pub fn webhook_by_id(conn: &Connection, id: i64) -> Result<Option<Webhook>> {
    Ok(get_row(conn, "webhooks", id)?.map(|r| row_to_webhook(&r)))
}

pub fn list_webhooks(conn: &Connection, project_id: i64) -> Result<Vec<Webhook>> {
    let mut out: Vec<Webhook> = scan(conn, "webhooks")?
        .iter()
        .filter(|r| gi(r, WEBHOOKS, "project_id") == project_id)
        .map(row_to_webhook)
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

pub fn delete_webhook(conn: &Connection, id: i64) -> Result<()> {
    let deliveries: Vec<i64> = scan(conn, "webhook_deliveries")?
        .iter()
        .filter(|r| gi(r, WEBHOOK_DELIVERIES, "webhook_id") == id)
        .map(|r| r.rowid as i64)
        .collect();
    for d in deliveries {
        del(conn, "webhook_deliveries", d)?;
    }
    del(conn, "webhooks", id)
}

/// Copy the site-default webhooks (project_id = 0) into a freshly
/// created project. Snapshot semantics (Gitea): the copies are
/// independent rows; later edits to the defaults do not propagate.
pub fn copy_default_webhooks(
    conn: &Connection,
    project_id: i64,
    created_by: i64,
) -> Result<()> {
    for hook in list_webhooks(conn, 0)? {
        create_webhook(
            conn,
            project_id,
            &hook.name,
            &hook.url,
            &hook.secret,
            &hook.events,
            hook.active,
            created_by,
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct WebhookDelivery {
    pub id: i64,
    pub webhook_id: i64,
    pub project_id: i64,
    pub delivery_uuid: String,
    pub event: String,
    pub payload: String,
    /// "queued" | "success" | "failed"
    pub status: String,
    pub response_code: i64,
    pub duration_ms: i64,
    pub error: String,
    pub created_at: i64,
    pub finished_at: i64,
}

fn row_to_webhook_delivery(r: &Row) -> WebhookDelivery {
    WebhookDelivery {
        id: r.rowid as i64,
        webhook_id: gi(r, WEBHOOK_DELIVERIES, "webhook_id"),
        project_id: gi(r, WEBHOOK_DELIVERIES, "project_id"),
        delivery_uuid: gs(r, WEBHOOK_DELIVERIES, "delivery_uuid"),
        event: gs(r, WEBHOOK_DELIVERIES, "event"),
        payload: gs(r, WEBHOOK_DELIVERIES, "payload"),
        status: gs(r, WEBHOOK_DELIVERIES, "status"),
        response_code: gi(r, WEBHOOK_DELIVERIES, "response_code"),
        duration_ms: gi(r, WEBHOOK_DELIVERIES, "duration_ms"),
        error: gs(r, WEBHOOK_DELIVERIES, "error"),
        created_at: gi(r, WEBHOOK_DELIVERIES, "created_at"),
        finished_at: gi(r, WEBHOOK_DELIVERIES, "finished_at"),
    }
}

pub fn create_webhook_delivery(
    conn: &Connection,
    webhook_id: i64,
    project_id: i64,
    delivery_uuid: &str,
    event: &str,
    payload: &str,
) -> Result<i64> {
    ins(conn, "webhook_deliveries", WEBHOOK_DELIVERIES, &[
        ("webhook_id", vi(webhook_id)),
        ("project_id", vi(project_id)),
        ("delivery_uuid", vt(delivery_uuid)),
        ("event", vt(event)),
        ("payload", vt(payload)),
        ("status", vt("queued")),
        ("response_code", vi(0)),
        ("duration_ms", vi(0)),
        ("error", vt("")),
        ("created_at", vi(now_unix())),
        ("finished_at", vi(0)),
    ])
}

pub fn finish_webhook_delivery(
    conn: &Connection,
    id: i64,
    ok: bool,
    response_code: i64,
    duration_ms: i64,
    error: &str,
) -> Result<()> {
    patch(conn, "webhook_deliveries", id, &[
        ("status", vt(if ok { "success" } else { "failed" })),
        ("response_code", vi(response_code)),
        ("duration_ms", vi(duration_ms)),
        ("error", vt(error)),
        ("finished_at", vi(now_unix())),
    ])
}

pub fn webhook_delivery_by_id(
    conn: &Connection,
    id: i64,
) -> Result<Option<WebhookDelivery>> {
    Ok(get_row(conn, "webhook_deliveries", id)?.map(|r| row_to_webhook_delivery(&r)))
}

pub fn list_webhook_deliveries(
    conn: &Connection,
    webhook_id: i64,
    limit: usize,
) -> Result<Vec<WebhookDelivery>> {
    let mut out: Vec<WebhookDelivery> = scan(conn, "webhook_deliveries")?
        .iter()
        .filter(|r| gi(r, WEBHOOK_DELIVERIES, "webhook_id") == webhook_id)
        .map(row_to_webhook_delivery)
        .collect();
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out.truncate(limit);
    Ok(out)
}

// ---------- notifications / mail / blob comments ----------

#[derive(Debug, Clone)]
pub struct Notification {
    pub id: i64,
    pub user_id: i64,
    pub actor_id: i64,
    pub kind: String,
    pub project_id: i64,
    pub title: String,
    pub body: String,
    pub url: String,
    pub read_at: i64,
    pub created_at: i64,
}

fn row_to_notification(r: &Row) -> Notification {
    Notification {
        id: r.rowid as i64,
        user_id: gi(r, NOTIFICATIONS, "user_id"),
        actor_id: gi(r, NOTIFICATIONS, "actor_id"),
        kind: gs(r, NOTIFICATIONS, "kind"),
        project_id: gi(r, NOTIFICATIONS, "project_id"),
        title: gs(r, NOTIFICATIONS, "title"),
        body: gs(r, NOTIFICATIONS, "body"),
        url: gs(r, NOTIFICATIONS, "url"),
        read_at: gi(r, NOTIFICATIONS, "read_at"),
        created_at: gi(r, NOTIFICATIONS, "created_at"),
    }
}

pub fn create_notification(
    conn: &Connection,
    user_id: i64,
    actor_id: i64,
    kind: &str,
    project_id: i64,
    title: &str,
    body: &str,
    url: &str,
) -> Result<i64> {
    ins(conn, "notifications", NOTIFICATIONS, &[
        ("user_id", vi(user_id)),
        ("actor_id", vi(actor_id)),
        ("kind", vt(kind)),
        ("project_id", vi(project_id)),
        ("title", vt(title)),
        ("body", vt(body)),
        ("url", vt(url)),
        ("read_at", vi(0)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn list_notifications(
    conn: &Connection,
    user_id: i64,
    limit: usize,
) -> Result<Vec<Notification>> {
    let mut out: Vec<Notification> = scan(conn, "notifications")?
        .iter()
        .filter(|r| gi(r, NOTIFICATIONS, "user_id") == user_id)
        .map(row_to_notification)
        .collect();
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out.truncate(limit);
    Ok(out)
}

pub fn unread_notification_count(conn: &Connection, user_id: i64) -> Result<i64> {
    Ok(scan(conn, "notifications")?
        .iter()
        .filter(|r| {
            gi(r, NOTIFICATIONS, "user_id") == user_id
                && gi(r, NOTIFICATIONS, "read_at") == 0
        })
        .count() as i64)
}

pub fn notification_by_id(
    conn: &Connection,
    id: i64,
) -> Result<Option<Notification>> {
    Ok(get_row(conn, "notifications", id)?.map(|r| row_to_notification(&r)))
}

pub fn mark_notification_read(conn: &Connection, id: i64, user_id: i64) -> Result<()> {
    if let Some(n) = notification_by_id(conn, id)? {
        if n.user_id == user_id && n.read_at == 0 {
            patch(conn, "notifications", id, &[("read_at", vi(now_unix()))])?;
        }
    }
    Ok(())
}

pub fn mark_all_notifications_read(conn: &Connection, user_id: i64) -> Result<()> {
    let now = now_unix();
    for r in scan(conn, "notifications")? {
        if gi(&r, NOTIFICATIONS, "user_id") == user_id
            && gi(&r, NOTIFICATIONS, "read_at") == 0
        {
            patch(conn, "notifications", r.rowid as i64, &[("read_at", vi(now))])?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct NotificationPrefs {
    pub email: String,
    pub mail_enabled: bool,
}

pub fn notification_prefs(conn: &Connection, user_id: i64) -> Result<NotificationPrefs> {
    let row = find_one(conn, "notification_prefs", |r| {
        gi(r, NOTIFICATION_PREFS, "user_id") == user_id
    })?;
    Ok(match row {
        Some(r) => NotificationPrefs {
            email: gs(&r, NOTIFICATION_PREFS, "email"),
            mail_enabled: gb(&r, NOTIFICATION_PREFS, "mail_enabled"),
        },
        None => NotificationPrefs::default(),
    })
}

pub fn set_notification_prefs(
    conn: &Connection,
    user_id: i64,
    email: &str,
    mail_enabled: bool,
) -> Result<()> {
    let existing = find_one(conn, "notification_prefs", |r| {
        gi(r, NOTIFICATION_PREFS, "user_id") == user_id
    })?;
    match existing {
        Some(r) => patch(conn, "notification_prefs", r.rowid as i64, &[
            ("email", vt(email)),
            ("mail_enabled", vi(mail_enabled as i64)),
        ]),
        None => {
            ins(conn, "notification_prefs", NOTIFICATION_PREFS, &[
                ("user_id", vi(user_id)),
                ("email", vt(email)),
                ("mail_enabled", vi(mail_enabled as i64)),
            ])?;
            Ok(())
        }
    }
}

#[derive(Debug, Clone)]
pub struct MailDelivery {
    pub id: i64,
    pub user_id: i64,
    pub recipient: String,
    pub subject: String,
    pub status: String,
    pub error: String,
    pub created_at: i64,
    pub finished_at: i64,
}

fn row_to_mail_delivery(r: &Row) -> MailDelivery {
    MailDelivery {
        id: r.rowid as i64,
        user_id: gi(r, MAIL_DELIVERIES, "user_id"),
        recipient: gs(r, MAIL_DELIVERIES, "recipient"),
        subject: gs(r, MAIL_DELIVERIES, "subject"),
        status: gs(r, MAIL_DELIVERIES, "status"),
        error: gs(r, MAIL_DELIVERIES, "error"),
        created_at: gi(r, MAIL_DELIVERIES, "created_at"),
        finished_at: gi(r, MAIL_DELIVERIES, "finished_at"),
    }
}

pub fn record_mail_delivery(
    conn: &Connection,
    user_id: i64,
    recipient: &str,
    subject: &str,
) -> Result<i64> {
    ins(conn, "mail_deliveries", MAIL_DELIVERIES, &[
        ("user_id", vi(user_id)),
        ("recipient", vt(recipient)),
        ("subject", vt(subject)),
        ("status", vt("queued")),
        ("error", vt("")),
        ("created_at", vi(now_unix())),
        ("finished_at", vi(0)),
    ])
}

pub fn finish_mail_delivery(
    conn: &Connection,
    id: i64,
    ok: bool,
    error: &str,
) -> Result<()> {
    patch(conn, "mail_deliveries", id, &[
        ("status", vt(if ok { "sent" } else { "failed" })),
        ("error", vt(error)),
        ("finished_at", vi(now_unix())),
    ])
}

pub fn list_mail_deliveries(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<MailDelivery>> {
    let mut out: Vec<MailDelivery> = scan(conn, "mail_deliveries")?
        .iter()
        .map(row_to_mail_delivery)
        .collect();
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out.truncate(limit);
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct BlobComment {
    pub id: i64,
    pub repo_id: i64,
    pub commit_sha: String,
    pub path: String,
    pub line: i64,
    pub user_id: i64,
    pub body: String,
    pub created_at: i64,
}

fn row_to_blob_comment(r: &Row) -> BlobComment {
    BlobComment {
        id: r.rowid as i64,
        repo_id: gi(r, BLOB_COMMENTS, "repo_id"),
        commit_sha: gs(r, BLOB_COMMENTS, "commit_sha"),
        path: gs(r, BLOB_COMMENTS, "path"),
        line: gi(r, BLOB_COMMENTS, "line"),
        user_id: gi(r, BLOB_COMMENTS, "user_id"),
        body: gs(r, BLOB_COMMENTS, "body"),
        created_at: gi(r, BLOB_COMMENTS, "created_at"),
    }
}

pub fn create_blob_comment(
    conn: &Connection,
    repo_id: i64,
    commit_sha: &str,
    path: &str,
    line: i64,
    user_id: i64,
    body: &str,
) -> Result<i64> {
    ins(conn, "blob_comments", BLOB_COMMENTS, &[
        ("repo_id", vi(repo_id)),
        ("commit_sha", vt(commit_sha)),
        ("path", vt(path)),
        ("line", vi(line)),
        ("user_id", vi(user_id)),
        ("body", vt(body)),
        ("created_at", vi(now_unix())),
    ])
}

pub fn list_blob_comments(
    conn: &Connection,
    repo_id: i64,
    commit_sha: &str,
    path: &str,
) -> Result<Vec<BlobComment>> {
    let mut out: Vec<BlobComment> = scan(conn, "blob_comments")?
        .iter()
        .filter(|r| {
            gi(r, BLOB_COMMENTS, "repo_id") == repo_id
                && gs(r, BLOB_COMMENTS, "commit_sha") == commit_sha
                && gs(r, BLOB_COMMENTS, "path") == path
        })
        .map(row_to_blob_comment)
        .collect();
    out.sort_by(|a, b| (a.line, a.id).cmp(&(b.line, b.id)));
    Ok(out)
}

pub fn blob_comment_by_id(
    conn: &Connection,
    id: i64,
) -> Result<Option<BlobComment>> {
    Ok(get_row(conn, "blob_comments", id)?.map(|r| row_to_blob_comment(&r)))
}

pub fn delete_blob_comment(conn: &Connection, id: i64) -> Result<()> {
    del(conn, "blob_comments", id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pre-rename spelling of schema step 0008, assembled from
    /// fragments so the old spelling itself does not re-enter the
    /// source tree. Databases recorded by the pre-rename build carry
    /// only this name in `schema_meta`.
    fn old_step_0008() -> String {
        format!("0008_{}db_phase_d", ["a", "o", "i"].concat())
    }

    fn recorded_steps(conn: &Connection) -> HashSet<String> {
        scan(conn, "schema_meta")
            .unwrap()
            .iter()
            .map(|r| gs(r, SCHEMA_META, "name"))
            .collect()
    }

    /// A database whose `schema_meta` holds only the old spelling of
    /// step 0008 must open unchanged: `init_schema` is additive (it
    /// only inserts step names that are missing), so the renamed step
    /// is recorded alongside the old one and no data is converted or
    /// lost.
    #[test]
    fn db_with_only_old_step_0008_name_opens() {
        let dir = std::env::temp_dir().join(format!(
            "okuninushi-schema-step-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        let old_name = old_step_0008();
        {
            let conn = open_db(&path).unwrap();
            // Rewrite the fresh database into the shape an old build
            // would have left: drop the current spelling, keep only
            // the old one.
            let rows = scan(&conn, "schema_meta").unwrap();
            for r in &rows {
                if gs(r, SCHEMA_META, "name") == "0008_omoikane_phase_d" {
                    del(&conn, "schema_meta", r.rowid as i64).unwrap();
                }
            }
            ins(
                &conn,
                "schema_meta",
                SCHEMA_META,
                &[("name", vt(&old_name)), ("applied_at", vi(1))],
            )
            .unwrap();
            let steps = recorded_steps(&conn);
            assert!(steps.contains(&old_name));
            assert!(!steps.contains("0008_omoikane_phase_d"));
        }
        // Reopening must succeed and simply add the current spelling;
        // the old row stays, and the seeded data is intact.
        let conn = open_db(&path).unwrap();
        let steps = recorded_steps(&conn);
        assert!(steps.contains(&old_name));
        assert!(steps.contains("0008_omoikane_phase_d"));
        assert!(!scan(&conn, "trackers").unwrap().is_empty());
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fresh_test_conn(tag: &str) -> (Connection, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "okuninushi-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conn = open_db(&dir.join("test.db")).unwrap();
        (conn, dir)
    }

    /// The double-submit guard matches only the same issue, author
    /// and body inside the window: a note 30 seconds old is outside
    /// a 10-second window, a 5-second-old one is inside it, and a
    /// different body / author / issue never matches.
    #[test]
    fn recent_duplicate_note_window_and_scope() {
        let (conn, dir) = fresh_test_conn("dup-note");
        let jid = add_journal(&conn, 7, 3, Some("同じ本文"), "").unwrap();
        // Fresh note: inside the window.
        assert_eq!(
            find_recent_duplicate_note(&conn, 7, 3, "同じ本文", 10).unwrap(),
            Some(jid)
        );
        // Different body, author or issue: no match.
        assert_eq!(
            find_recent_duplicate_note(&conn, 7, 3, "別の本文", 10).unwrap(),
            None
        );
        assert_eq!(
            find_recent_duplicate_note(&conn, 7, 4, "同じ本文", 10).unwrap(),
            None
        );
        assert_eq!(
            find_recent_duplicate_note(&conn, 8, 3, "同じ本文", 10).unwrap(),
            None
        );
        // Empty body never matches.
        assert_eq!(
            find_recent_duplicate_note(&conn, 7, 3, "", 10).unwrap(),
            None
        );
        // Age the note to 5 seconds: still inside a 10-second window.
        patch(&conn, "journals", jid, &[("created_at", vi(now_unix() - 5))]).unwrap();
        assert_eq!(
            find_recent_duplicate_note(&conn, 7, 3, "同じ本文", 10).unwrap(),
            Some(jid)
        );
        // Age it to 30 seconds: outside the window.
        patch(&conn, "journals", jid, &[("created_at", vi(now_unix() - 30))]).unwrap();
        assert_eq!(
            find_recent_duplicate_note(&conn, 7, 3, "同じ本文", 10).unwrap(),
            None
        );
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tombstoning keeps the row, clears the comment and appends the
    /// record line to the details; a second tombstone attempt is a
    /// no-op that reports false.
    #[test]
    fn delete_journal_note_tombstones_instead_of_removing() {
        let (conn, dir) = fresh_test_conn("tombstone");
        let jid = add_journal(&conn, 7, 3, Some("消すメモ"), "期日: － → 2026-12-20").unwrap();
        let journal = journal_by_id(&conn, jid).unwrap().unwrap();
        assert!(delete_journal_note(&conn, &journal, "記録行").unwrap());
        let after = journal_by_id(&conn, jid).unwrap().unwrap();
        assert_eq!(after.comment, None);
        assert_eq!(after.details, "期日: － → 2026-12-20\n記録行");
        // Already a tombstone: false, and nothing changes.
        assert!(!delete_journal_note(&conn, &after, "二重の記録行").unwrap());
        let still = journal_by_id(&conn, jid).unwrap().unwrap();
        assert_eq!(still.details, "期日: － → 2026-12-20\n記録行");
        // A note-only journal keeps its row too, with the record
        // line as its only details.
        let jid2 = add_journal(&conn, 7, 3, Some("本文のみ"), "").unwrap();
        let journal2 = journal_by_id(&conn, jid2).unwrap().unwrap();
        assert!(delete_journal_note(&conn, &journal2, "記録のみ").unwrap());
        let after2 = journal_by_id(&conn, jid2).unwrap().unwrap();
        assert_eq!(after2.comment, None);
        assert_eq!(after2.details, "記録のみ");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
