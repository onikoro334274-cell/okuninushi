//! Plugin system — Redmine-style, process-separated (DESIGN.md 5.8).
//!
//! Trust model (see docs/plugins.md):
//! - Installing a plugin means placing files under `plugins/` on the
//!   server filesystem. Only the server administrator can do that, and
//!   it implies trusting the plugin's code — exactly like Redmine.
//!   There is deliberately NO web upload/install path: the web UI can
//!   only enable/disable already-installed plugins per project and
//!   edit their settings.
//! - Delivery is fire-and-forget: events are queued to a single
//!   dispatcher thread, so request handling never blocks on a plugin.
//! - Command plugins are exec'd directly as an argv array (never via
//!   a shell), receive the event JSON on stdin only, and run with a
//!   cleared environment (a minimal PATH/LANG plus OKUNINUSHI_* markers)
//!   so no server secret (admin password, tokens) can leak into them.
//! - Event JSON carries only the data a plugin needs: no API tokens,
//!   no password hashes, no session material, ever.
//! - HTTP endpoints come only from the manifest the administrator
//!   wrote. Deliveries to link-local / cloud-metadata addresses
//!   (169.254.0.0/16, fe80::/10) are refused as an SSRF guard; the
//!   resolved address is what gets connected to.
//! - Every delivery is bounded: a timeout, a cap on concurrent
//!   deliveries, and a cap on captured plugin output. Outcomes and
//!   enable/disable/settings changes are written to the audit tables
//!   (plugin_deliveries / plugin_audit).
//!
//! Providers: a plugin may also declare
//! `provides: code.symbols` in its manifest, which opts it into a
//! second, *synchronous* call path — the host asks a question (JSON
//! on stdin / POST body) and reads one JSON answer. The event path
//! above is unchanged and never waits for a reply. Provider calls
//! are bounded even more tightly (short timeout, response cap, a
//! small concurrency slot, a circuit breaker), every failure simply
//! means "no provider answer" for the caller, and a provider only
//! serves a project when a site administrator has allowed it
//! site-wide AND the project has enabled it. See
//! docs/plugin-provider-design.md.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::db::{self, Project};
use crate::AppState;

const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_DELIVERIES: usize = 4;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

// Provider (query) path bounds — all enforced by the host, never
// trusted to the plugin (design doc section 3.2).
const QUERY_MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_CONCURRENT_QUERIES: usize = 2;
const QUERY_RESULT_LIMIT: usize = 50;
const BREAKER_THRESHOLD: u32 = 3;
const BREAKER_COOLDOWN: Duration = Duration::from_secs(60);
/// plugin_deliveries.event value used for provider call failures.
const QUERY_EVENT_LABEL: &str = "query:code.symbols";
/// The one capability the host implements in v1.
pub const CAPABILITY_SYMBOLS: &str = "code.symbols";

static ACTIVE_DELIVERIES: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_QUERIES: AtomicUsize = AtomicUsize::new(0);
static SENDER: OnceLock<Mutex<mpsc::Sender<Event>>> = OnceLock::new();

/// Provider call timeout: 3 seconds by default (the design fixes
/// this host-side so a slow plugin cannot make every search slow);
/// adjustable only via the environment, never per plugin.
fn query_timeout() -> Duration {
    static TIMEOUT: OnceLock<Duration> = OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        std::env::var("OKUNINUSHI_PROVIDER_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|s| (1..=30).contains(s))
            .map(Duration::from_secs)
            .unwrap_or(Duration::from_secs(3))
    })
}

// ---------- manifest ----------

#[derive(Debug, Clone)]
pub struct SettingSchema {
    pub key: String,
    /// string | number | bool | text
    pub ty: String,
    pub default: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub endpoint: Option<String>,
    /// Raw command line from the manifest; split into an argv array
    /// at delivery time and exec'd directly (never through a shell).
    pub command: Option<String>,
    pub hooks: Vec<String>,
    pub settings: Vec<SettingSchema>,
    pub dir: PathBuf,
    /// Capabilities this plugin can answer queries for.
    /// Empty for plain event plugins.
    pub provides: Vec<String>,
    /// The manifest's accuracy declaration for provider results,
    /// verbatim ("heuristic" / "exact" / anything else / absent).
    /// Use `accuracy()` for the effective value.
    pub accuracy_declared: Option<String>,
}

impl Manifest {
    pub fn subscribes(&self, kind: &str) -> bool {
        self.hooks.iter().any(|h| h == kind || h == "*")
    }

    pub fn is_provider(&self) -> bool {
        !self.provides.is_empty()
    }

    pub fn provides_capability(&self, capability: &str) -> bool {
        self.provides.iter().any(|c| c == capability)
    }

    /// Effective accuracy of this plugin's provider results. Only an
    /// explicit `exact` declaration is taken at face value; a
    /// missing or unrecognized value falls back to `heuristic`, so
    /// the host's fixed caution note is shown unless the plugin
    /// positively declared an exact index (honesty by default —
    /// design doc section 4). A missing declaration therefore never
    /// invalidates the manifest.
    pub fn accuracy(&self) -> &'static str {
        match self.accuracy_declared.as_deref() {
            Some("exact") => "exact",
            _ => "heuristic",
        }
    }
}

/// Directory holding installed plugins (`<dir>/<plugin-id>/plugin.yml`).
/// Resolution mirrors the locale files: `OKUNINUSHI_PLUGINS_DIR`, then
/// `plugins/` next to the executable, then `./plugins`, then
/// `<data dir>/plugins`.
pub fn plugins_dir(state: &AppState) -> PathBuf {
    if let Ok(d) = std::env::var("OKUNINUSHI_PLUGINS_DIR") {
        let p = PathBuf::from(d);
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("plugins");
            if p.is_dir() {
                return p;
            }
        }
    }
    let p = PathBuf::from("plugins");
    if p.is_dir() {
        return p;
    }
    state.config.data_dir.join("plugins")
}

/// Scan the plugins directory and parse every `plugin.yml` found.
/// Unreadable or invalid manifests are skipped with a log line.
pub fn load_manifests(state: &AppState) -> Vec<Manifest> {
    let dir = plugins_dir(state);
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let manifest_path = path.join("plugin.yml");
        let Ok(text) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        match parse_manifest(&text) {
            Some(mut m) => {
                m.dir = path;
                out.push(m);
            }
            None => eprintln!(
                "okuninushi: plugins: skipping {} (invalid plugin.yml)",
                manifest_path.display()
            ),
        }
    }
    out
}

fn valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Split a `key: value` line at the first ": " (or a trailing ':'),
/// so values may themselves contain ':' (URLs, times, ...).
/// Shared with the theme manifest parser (themes.rs) so plugin.yml
/// and theme.yml follow exactly the same flat YAML subset.
pub(crate) fn split_kv(line: &str) -> Option<(&str, &str)> {
    if let Some(idx) = line.find(": ") {
        Some((&line[..idx], line[idx + 2..].trim()))
    } else if let Some(stripped) = line.strip_suffix(':') {
        Some((stripped, ""))
    } else {
        None
    }
}

pub(crate) fn unquote(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        v.to_string()
    }
}

/// Parse the flat YAML subset used by plugin.yml:
/// - `key: value` scalars (id, name, version, description, author,
///   endpoint, command)
/// - `hooks:` as an inline comma list or a following `- item` block
/// - settings schema as dotted keys: `setting.<key>.type|default|label`
fn parse_manifest(text: &str) -> Option<Manifest> {
    let mut scalars: HashMap<String, String> = HashMap::new();
    let mut hooks: Vec<String> = Vec::new();
    let mut provides: Vec<String> = Vec::new();
    let mut setting_order: Vec<String> = Vec::new();
    let mut setting_fields: HashMap<String, HashMap<String, String>> = HashMap::new();

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        i += 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = split_kv(line) else {
            continue;
        };
        let key = key.trim();
        if key == "hooks" || key == "provides" {
            // Comma list, inline or as a following "- item" block —
            // the same two shapes for both list keys.
            let list = if key == "hooks" { &mut hooks } else { &mut provides };
            if value.is_empty() {
                // Block style: following "- item" lines.
                while i < lines.len() {
                    let item_line = lines[i].trim();
                    if item_line.is_empty() || item_line.starts_with('#') {
                        i += 1;
                        continue;
                    }
                    if let Some(item) = item_line.strip_prefix("- ") {
                        list.push(unquote(item));
                        i += 1;
                    } else if item_line == "-" {
                        i += 1;
                    } else {
                        break;
                    }
                }
            } else {
                for item in value.split(',') {
                    let item = item.trim();
                    if !item.is_empty() {
                        list.push(unquote(item));
                    }
                }
            }
            continue;
        }
        if let Some(rest) = key.strip_prefix("setting.") {
            // setting.<key>.<field>
            if let Some((skey, field)) = rest.rsplit_once('.') {
                if !setting_fields.contains_key(skey) {
                    setting_order.push(skey.to_string());
                }
                setting_fields
                    .entry(skey.to_string())
                    .or_default()
                    .insert(field.to_string(), unquote(value));
            }
            continue;
        }
        scalars.insert(key.to_string(), unquote(value));
    }

    let id = scalars.get("id")?.clone();
    if !valid_plugin_id(&id) {
        return None;
    }
    let endpoint = scalars
        .get("endpoint")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let command = scalars
        .get("command")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if endpoint.is_none() && command.is_none() {
        return None; // nowhere to deliver to
    }
    let mut settings = Vec::new();
    for skey in setting_order {
        let fields = setting_fields.remove(&skey).unwrap_or_default();
        let ty = fields
            .get("type")
            .cloned()
            .unwrap_or_else(|| "string".to_string());
        let ty = if ["string", "number", "bool", "text"].contains(&ty.as_str()) {
            ty
        } else {
            "string".to_string()
        };
        settings.push(SettingSchema {
            label: fields.get("label").cloned().unwrap_or_else(|| skey.clone()),
            default: fields.get("default").cloned().unwrap_or_default(),
            ty,
            key: skey,
        });
    }
    Some(Manifest {
        name: scalars
            .get("name")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone()),
        version: scalars.get("version").cloned().unwrap_or_default(),
        description: scalars.get("description").cloned().unwrap_or_default(),
        author: scalars.get("author").cloned().unwrap_or_default(),
        endpoint,
        command,
        hooks,
        settings,
        id,
        dir: PathBuf::new(), // filled in by load_manifests
        provides,
        accuracy_declared: scalars
            .get("accuracy")
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty()),
    })
}

// ---------- events ----------

/// One event to fan out to plugins. Carries ids and transient text
/// only; the dispatcher loads the current entity state from the DB
/// when it builds the payload, and `emit` itself never touches the
/// DB — so it is safe to call while a request handler holds the DB
/// lock, and it never blocks the request.
#[derive(Debug, Clone)]
pub struct Event {
    pub kind: &'static str,
    pub project_id: i64,
    pub actor_id: i64,
    pub issue_id: Option<i64>,
    pub pr_id: Option<i64>,
    pub repo_id: Option<i64>,
    pub time_entry_id: Option<i64>,
    pub comment: Option<String>,
    pub changes: Option<String>,
    /// (sha, message) pairs for repo.push.
    pub commits: Vec<(String, String)>,
}

impl Event {
    fn base(kind: &'static str, project_id: i64, actor_id: i64) -> Event {
        Event {
            kind,
            project_id,
            actor_id,
            issue_id: None,
            pr_id: None,
            repo_id: None,
            time_entry_id: None,
            comment: None,
            changes: None,
            commits: Vec::new(),
        }
    }

    pub fn issue(kind: &'static str, project_id: i64, actor_id: i64, issue_id: i64) -> Event {
        let mut ev = Event::base(kind, project_id, actor_id);
        ev.issue_id = Some(issue_id);
        ev
    }

    pub fn with_comment(mut self, comment: String) -> Event {
        self.comment = Some(comment);
        self
    }

    pub fn with_changes(mut self, changes: String) -> Event {
        self.changes = Some(changes);
        self
    }

    pub fn pull(kind: &'static str, project_id: i64, actor_id: i64, pr_id: i64) -> Event {
        let mut ev = Event::base(kind, project_id, actor_id);
        ev.pr_id = Some(pr_id);
        ev
    }

    pub fn time_entry(project_id: i64, actor_id: i64, issue_id: i64, entry_id: i64) -> Event {
        let mut ev = Event::base("time_entry.created", project_id, actor_id);
        ev.issue_id = Some(issue_id);
        ev.time_entry_id = Some(entry_id);
        ev
    }

    pub fn push(
        project_id: i64,
        actor_id: i64,
        repo_id: i64,
        commits: Vec<(String, String)>,
    ) -> Event {
        let mut ev = Event::base("repo.push", project_id, actor_id);
        ev.repo_id = Some(repo_id);
        ev.commits = commits;
        ev
    }
}

/// Start the dispatcher thread. Called once from `serve()`; `emit`
/// is a no-op until this runs (e.g. in CLI subcommands).
pub fn init(state: AppState) {
    let (tx, rx) = mpsc::channel::<Event>();
    if SENDER.set(Mutex::new(tx)).is_err() {
        return;
    }
    std::thread::spawn(move || {
        while let Ok(ev) = rx.recv() {
            dispatch(&state, &ev);
        }
    });
}

/// Queue an event for plugin delivery. Fire-and-forget.
pub fn emit(ev: Event) {
    if let Some(tx) = SENDER.get() {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(ev);
        }
    }
}

/// Deliver an event synchronously, in the calling process. Used by
/// short-lived CLI processes (the SSH shell, ssh.rs) that exit before
/// the background dispatcher thread could deliver anything.
pub fn dispatch_now(state: &AppState, ev: &Event) {
    dispatch(state, ev);
}

// ---------- JSON writing (hand-rolled, like api.rs) ----------

fn esc_json(s: &str) -> String {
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

fn jstr(s: &str) -> String {
    format!("\"{}\"", esc_json(s))
}

fn jopt_str(v: &Option<String>) -> String {
    match v {
        Some(s) => jstr(s),
        None => "null".to_string(),
    }
}

fn jopt_f64(v: &Option<f64>) -> String {
    match v {
        Some(n) => format!("{n}"),
        None => "null".to_string(),
    }
}

fn login_of(conn: &db::Connection, user_id: i64) -> String {
    db::user_by_id(conn, user_id)
        .ok()
        .flatten()
        .map(|u| u.login)
        .unwrap_or_default()
}

fn issue_json(conn: &db::Connection, issue: &db::Issue) -> String {
    let status = db::status_by_id(conn, issue.status_id)
        .ok()
        .flatten()
        .map(|s| s.name)
        .unwrap_or_default();
    let tracker = db::tracker_by_id(conn, issue.tracker_id)
        .ok()
        .flatten()
        .map(|t| t.name)
        .unwrap_or_default();
    format!(
        "{{\"id\":{},\"number\":{},\"subject\":{},\"description\":{},\"tracker\":{},\
         \"status\":{},\"priority\":{},\"author\":{},\"assignee\":{},\"done_ratio\":{},\
         \"start_date\":{},\"due_date\":{},\"estimated_hours\":{},\
         \"created_at\":{},\"updated_at\":{}}}",
        issue.id,
        issue.number,
        jstr(&issue.subject),
        jstr(&issue.description),
        jstr(&tracker),
        jstr(&status),
        issue.priority,
        jstr(&login_of(conn, issue.author_id)),
        match issue.assignee_id {
            Some(id) => jstr(&login_of(conn, id)),
            None => "null".to_string(),
        },
        issue.done_ratio,
        jopt_str(&issue.start_date),
        jopt_str(&issue.due_date),
        jopt_f64(&issue.estimated_hours),
        issue.created_at,
        issue.updated_at
    )
}

fn pull_json(conn: &db::Connection, pr: &db::PullRequest) -> String {
    let repo_name = db::repo_by_id(conn, pr.repository_id)
        .ok()
        .flatten()
        .map(|r| r.name)
        .unwrap_or_default();
    format!(
        "{{\"id\":{},\"number\":{},\"repository\":{},\"source_branch\":{},\
         \"target_branch\":{},\"title\":{},\"body\":{},\"status\":{},\"author\":{},\
         \"merged_by\":{},\"merge_method\":{}}}",
        pr.id,
        pr.number,
        jstr(&repo_name),
        jstr(&pr.source_branch),
        jstr(&pr.target_branch),
        jstr(&pr.title),
        jstr(&pr.body),
        jstr(&pr.status),
        jstr(&login_of(conn, pr.author_id)),
        match pr.merged_by {
            Some(id) => jstr(&login_of(conn, id)),
            None => "null".to_string(),
        },
        jopt_str(&pr.merge_method),
    )
}

// ---------- dispatch ----------

fn dispatch(state: &AppState, ev: &Event) {
    let manifests = load_manifests(state);
    if manifests.is_empty() {
        return;
    }
    let conn = match state.db.lock() {
        Ok(c) => c,
        Err(_) => return,
    };
    let project = match db::project_by_id(&conn, ev.project_id) {
        Ok(Some(p)) => p,
        _ => return,
    };
    let actor = match db::user_by_id(&conn, ev.actor_id) {
        Ok(Some(u)) => u,
        _ => return,
    };
    // Build the entity payload. Only the data a plugin needs is
    // included — never credentials or session material.
    let (data_key, data_json) = match ev.kind {
        "issue.created" | "issue.updated" | "issue.commented" => {
            let issue = ev
                .issue_id
                .and_then(|id| db::issue_by_id(&conn, id).ok().flatten());
            match issue {
                Some(i) => ("issue", issue_json(&conn, &i)),
                None => return,
            }
        }
        "pull.created" | "pull.merged" => {
            let pr = ev
                .pr_id
                .and_then(|id| db::pr_by_id(&conn, id).ok().flatten());
            match pr {
                Some(p) => ("pull_request", pull_json(&conn, &p)),
                None => return,
            }
        }
        "time_entry.created" => {
            let entry = ev
                .time_entry_id
                .and_then(|id| db::time_entry_by_id(&conn, id).ok().flatten());
            let issue = ev
                .issue_id
                .and_then(|id| db::issue_by_id(&conn, id).ok().flatten());
            match (entry, issue) {
                (Some(e), Some(i)) => (
                    "time_entry",
                    format!(
                        "{{\"id\":{},\"issue_number\":{},\"spent_on\":{},\"hours\":{},\
                         \"activity\":{},\"comment\":{},\"user\":{}}}",
                        e.id,
                        i.number,
                        jstr(&e.spent_on),
                        e.hours,
                        jstr(&e.activity),
                        jstr(&e.comment),
                        jstr(&login_of(&conn, e.user_id)),
                    ),
                ),
                _ => return,
            }
        }
        "repo.push" => {
            let repo = ev
                .repo_id
                .and_then(|id| db::repo_by_id(&conn, id).ok().flatten());
            match repo {
                Some(r) => {
                    let commits: Vec<String> = ev
                        .commits
                        .iter()
                        .map(|(sha, msg)| {
                            format!(
                                "{{\"sha\":{},\"message\":{}}}",
                                jstr(sha),
                                jstr(msg)
                            )
                        })
                        .collect();
                    (
                        "push",
                        format!(
                            "{{\"repository\":{},\"commits_count\":{},\"commits\":[{}]}}",
                            jstr(&r.name),
                            ev.commits.len(),
                            commits.join(",")
                        ),
                    )
                }
                None => return,
            }
        }
        _ => return,
    };
    let mut base = format!(
        "{{\"event\":{},\"occurred_at\":{},\
         \"project\":{{\"id\":{},\"key\":{},\"name\":{}}},\
         \"actor\":{{\"id\":{},\"login\":{},\"display_name\":{},\"is_ai\":{}}},\
         \"{}\":{}",
        jstr(ev.kind),
        db::now_unix(),
        project.id,
        jstr(&project.key),
        jstr(&project.name),
        actor.id,
        jstr(&actor.login),
        jstr(&actor.display_name),
        actor.is_ai,
        data_key,
        data_json
    );
    if let Some(c) = &ev.comment {
        base.push_str(&format!(",\"comment\":{}", jstr(c)));
    }
    if let Some(c) = &ev.changes {
        base.push_str(&format!(",\"changes\":{}", jstr(c)));
    }
    base.push('}');

    // Resolve targets: installed + subscribed + enabled for project.
    let mut targets: Vec<(Manifest, String)> = Vec::new();
    for m in manifests {
        if !m.subscribes(ev.kind) {
            continue;
        }
        if !db::plugin_enabled(&conn, project.id, &m.id).unwrap_or(false) {
            continue;
        }
        let stored: HashMap<String, String> =
            db::plugin_setting_values(&conn, project.id, &m.id)
                .unwrap_or_default()
                .into_iter()
                .collect();
        let settings_json = settings_json(&m, &stored);
        let mut payload = base.clone();
        payload.pop(); // drop trailing '}' to append settings
        payload.push_str(",\"settings\":");
        payload.push_str(&settings_json);
        payload.push('}');
        targets.push((m, payload));
    }
    drop(conn);

    for (m, payload) in targets {
        // Concurrency cap: a flood of events must not fork-bomb the
        // host. Over-cap deliveries are skipped and logged as failed.
        if ACTIVE_DELIVERIES.fetch_add(1, Ordering::SeqCst) >= MAX_CONCURRENT_DELIVERIES {
            ACTIVE_DELIVERIES.fetch_sub(1, Ordering::SeqCst);
            let conn = state.db.lock();
            if let Ok(conn) = conn {
                let _ = db::log_plugin_delivery(
                    &conn,
                    Some(project.id),
                    &m.id,
                    ev.kind,
                    false,
                    "skipped: too many concurrent deliveries",
                );
            }
            continue;
        }
        let state = state.clone();
        let kind = ev.kind;
        let project_id = project.id;
        let project_key = project.key.clone();
        std::thread::spawn(move || {
            let (ok, detail) = deliver(&m, kind, &project_key, &payload);
            if let Ok(conn) = state.db.lock() {
                let _ = db::log_plugin_delivery(
                    &conn,
                    Some(project_id),
                    &m.id,
                    kind,
                    ok,
                    &detail,
                );
            }
            ACTIVE_DELIVERIES.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Build the `settings` object for one plugin: schema defaults
/// overridden by the project's stored values, typed by the schema
/// (bool/number become JSON literals, everything else a string).
fn settings_json(m: &Manifest, stored: &HashMap<String, String>) -> String {
    let mut parts: Vec<String> = Vec::new();
    for s in &m.settings {
        let value = stored.get(&s.key).cloned().unwrap_or_else(|| s.default.clone());
        let rendered = match s.ty.as_str() {
            "bool" => {
                if matches!(value.as_str(), "true" | "1" | "on") {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            "number" => match value.parse::<f64>() {
                Ok(_) => value.clone(),
                Err(_) => jstr(&value),
            },
            _ => jstr(&value),
        };
        parts.push(format!("{}:{}", jstr(&s.key), rendered));
    }
    format!("{{{}}}", parts.join(","))
}

// ---------- delivery ----------

fn deliver(m: &Manifest, kind: &str, project_key: &str, payload: &str) -> (bool, String) {
    if let Some(endpoint) = &m.endpoint {
        deliver_http(endpoint, kind, &m.id, payload)
    } else if let Some(command) = &m.command {
        deliver_command(m, command, kind, project_key, payload)
    } else {
        (false, "manifest has neither endpoint nor command".to_string())
    }
}

/// SSRF guard: refuse link-local addresses (169.254.0.0/16 IPv4,
/// fe80::/10 IPv6), which cover cloud metadata endpoints.
fn is_link_local(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 169 && o[1] == 254
        }
        std::net::IpAddr::V6(v6) => {
            let seg = v6.segments();
            seg[0] & 0xffc0 == 0xfe80
        }
    }
}

fn deliver_http(endpoint: &str, kind: &str, plugin_id: &str, payload: &str) -> (bool, String) {
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return (
            false,
            "only http:// endpoints are supported".to_string(),
        );
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(p) => (h.to_string(), p),
            Err(_) => return (false, format!("invalid endpoint port: {authority}")),
        },
        None => (authority.to_string(), 80),
    };
    // Resolve first and refuse link-local results (SSRF guard), then
    // connect to a checked address — the name is not re-resolved.
    let addrs: Vec<std::net::SocketAddr> = match (host.as_str(), port).to_socket_addrs_safe() {
        Ok(a) => a,
        Err(e) => return (false, format!("endpoint resolution failed: {e}")),
    };
    if addrs.is_empty() {
        return (false, "endpoint resolution returned no addresses".to_string());
    }
    if addrs.iter().any(|a| is_link_local(&a.ip())) {
        return (
            false,
            "refused: endpoint resolves to a link-local address".to_string(),
        );
    }
    let mut stream = match TcpStream::connect_timeout(&addrs[0], HTTP_CONNECT_TIMEOUT) {
        Ok(s) => s,
        Err(e) => return (false, format!("connect failed: {e}")),
    };
    let _ = stream.set_read_timeout(Some(DELIVERY_TIMEOUT));
    let _ = stream.set_write_timeout(Some(DELIVERY_TIMEOUT));
    let request = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         Content-Type: application/json\r\n\
         X-Okuninushi-Event: {kind}\r\n\
         X-Okuninushi-Plugin: {plugin_id}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    if let Err(e) = stream.write_all(request.as_bytes()) {
        return (false, format!("write failed: {e}"));
    }
    // Read the response, capped: a plugin cannot exhaust memory by
    // streaming an endless body back.
    let mut buf: Vec<u8> = Vec::new();
    let mut limited = stream.take((MAX_OUTPUT_BYTES + 1) as u64);
    if let Err(e) = limited.read_to_end(&mut buf) {
        return (false, format!("read failed: {e}"));
    }
    let text = String::from_utf8_lossy(&buf);
    let status: Option<u32> = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok());
    match status {
        Some(code) if (200..300).contains(&code) => (true, format!("HTTP {code}")),
        Some(code) => (false, format!("HTTP {code}")),
        None => (false, "no HTTP response".to_string()),
    }
}

/// Small helper so the resolution error type stays simple.
trait ToSocketAddrsSafe {
    fn to_socket_addrs_safe(&self) -> std::io::Result<Vec<std::net::SocketAddr>>;
}

impl ToSocketAddrsSafe for (&str, u16) {
    fn to_socket_addrs_safe(&self) -> std::io::Result<Vec<std::net::SocketAddr>> {
        use std::net::ToSocketAddrs;
        self.to_socket_addrs().map(|it| it.collect())
    }
}

fn deliver_command(
    m: &Manifest,
    command_line: &str,
    kind: &str,
    project_key: &str,
    payload: &str,
) -> (bool, String) {
    // argv split on whitespace — no shell, no quoting, no expansion,
    // so nothing from the event (or the manifest beyond the admin's
    // own words) is ever interpreted as shell syntax.
    let argv: Vec<&str> = command_line.split_whitespace().collect();
    if argv.is_empty() {
        return (false, "empty command".to_string());
    }
    let path_env = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..])
        .current_dir(&m.dir)
        // Cleared environment: only the minimum a script needs plus
        // Okuninushi markers. Server secrets (admin password env, any
        // tokens in the server's environment) are NOT inherited.
        .env_clear()
        .env("PATH", path_env)
        .env("LANG", "C.UTF-8")
        .env("OKUNINUSHI_EVENT", kind)
        .env("OKUNINUSHI_PLUGIN_ID", &m.id)
        .env("OKUNINUSHI_PROJECT_KEY", project_key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (false, format!("spawn failed: {e}")),
    };
    // Feed the event JSON on stdin (from a thread so a full pipe
    // cannot deadlock against the output readers).
    if let Some(mut stdin) = child.stdin.take() {
        let body = payload.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&body);
            let _ = stdin.flush();
        });
    }
    // Drain stdout/stderr with a size cap (excess is discarded, so a
    // chatty plugin cannot exhaust memory).
    let out_thread = spawn_drain(child.stdout.take());
    let err_thread = spawn_drain(child.stderr.take());

    let deadline = Instant::now() + DELIVERY_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return (false, format!("wait failed: {e}")),
        }
    };
    let stderr_bytes = err_thread.join().unwrap_or_default();
    let _ = out_thread.join();
    match status {
        None => (false, "timeout after 10s; process killed".to_string()),
        Some(s) if s.success() => (true, "exit code 0".to_string()),
        Some(s) => {
            let tail = String::from_utf8_lossy(&stderr_bytes);
            let tail: String = tail.trim().chars().take(200).collect();
            if tail.is_empty() {
                (false, format!("exit status {s}"))
            } else {
                (false, format!("exit status {s}: {tail}"))
            }
        }
    }
}

/// Read a child pipe to EOF on a thread, keeping at most `cap`
/// bytes but counting the full length, so the caller can tell an
/// oversized response from a complete one.
fn spawn_drain_counted<R: Read + Send + 'static>(
    pipe: Option<R>,
    cap: usize,
) -> std::thread::JoinHandle<(Vec<u8>, usize)> {
    std::thread::spawn(move || {
        let mut kept: Vec<u8> = Vec::new();
        let mut total: usize = 0;
        if let Some(mut p) = pipe {
            let mut chunk = [0u8; 8192];
            loop {
                match p.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        total += n;
                        if kept.len() < cap {
                            let room = cap - kept.len();
                            kept.extend_from_slice(&chunk[..n.min(room)]);
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        (kept, total)
    })
}

/// Read a child pipe to EOF on a thread, keeping at most
/// MAX_OUTPUT_BYTES and discarding the rest.
fn spawn_drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut kept: Vec<u8> = Vec::new();
        if let Some(mut p) = pipe {
            let mut chunk = [0u8; 8192];
            loop {
                match p.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if kept.len() < MAX_OUTPUT_BYTES {
                            let room = MAX_OUTPUT_BYTES - kept.len();
                            kept.extend_from_slice(&chunk[..n.min(room)]);
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        kept
    })
}

// ---------- providers: synchronous query path ----------
//
// A provider answers one question with one JSON document. Unlike
// event delivery this path is synchronous (the code search page
// waits for the answer while rendering), so its bounds are much
// tighter and every failure mode collapses to "no answer" — the
// host's own `git grep` search always renders regardless. Failures
// (and only failures) are written to plugin_deliveries with the
// event label `query:code.symbols`, per the design's audit rule.

/// Site-level approval for using a plugin as a provider, stored as
/// a site setting (no new table; the theme/registration settings
/// share the same store). Absent = not approved.
pub fn provider_site_allowed(conn: &db::Connection, plugin_id: &str) -> bool {
    let key = format!("provider_allowed:{plugin_id}");
    db::site_setting(conn, &key)
        .ok()
        .flatten()
        .map(|v| v == "1")
        .unwrap_or(false)
}

pub fn set_provider_site_allowed(
    conn: &db::Connection,
    plugin_id: &str,
    allowed: bool,
) -> Result<(), db::Error> {
    let key = format!("provider_allowed:{plugin_id}");
    db::set_site_setting(conn, &key, Some(if allowed { "1" } else { "0" }))
}

/// Resolve the provider that serves `capability` for a project:
/// installed, declaring the capability, allowed site-wide, and
/// enabled for the project. The project settings flow keeps at
/// most one enabled provider per capability; should the data ever
/// hold more, the lowest plugin id wins deterministically.
pub fn find_provider(
    state: &AppState,
    conn: &db::Connection,
    project_id: i64,
    capability: &str,
) -> Option<Manifest> {
    let mut manifests = load_manifests(state);
    manifests.sort_by(|a, b| a.id.cmp(&b.id));
    manifests.into_iter().find(|m| {
        m.provides_capability(capability)
            && provider_site_allowed(conn, &m.id)
            && db::plugin_enabled(conn, project_id, &m.id).unwrap_or(false)
    })
}

/// Disable every other enabled provider of the same capability in
/// this project (the "one provider per capability per project"
/// rule), auditing each change. Called after `keep` was enabled.
pub fn enforce_provider_exclusivity(
    conn: &db::Connection,
    manifests: &[Manifest],
    project_id: i64,
    keep: &Manifest,
    user_id: i64,
) {
    for other in manifests {
        if other.id == keep.id || !other.is_provider() {
            continue;
        }
        let shared = other
            .provides
            .iter()
            .find(|c| keep.provides_capability(c))
            .cloned();
        let Some(capability) = shared else { continue };
        if db::plugin_enabled(conn, project_id, &other.id).unwrap_or(false) {
            let _ = db::set_plugin_enabled(conn, project_id, &other.id, false);
            let _ = db::log_plugin_audit(
                conn,
                project_id,
                &other.id,
                "disabled",
                user_id,
                &format!("provider exclusivity: {capability} taken by {}", keep.id),
            );
        }
    }
}

// ----- circuit breaker (in-memory; a down plugin must not tax
// every search with a full timeout) -----

struct Breaker {
    consecutive_failures: u32,
    open_until: Option<Instant>,
}

static BREAKER: OnceLock<Mutex<HashMap<String, Breaker>>> = OnceLock::new();

fn breaker_map() -> &'static Mutex<HashMap<String, Breaker>> {
    BREAKER.get_or_init(|| Mutex::new(HashMap::new()))
}

fn breaker_allows(plugin_id: &str) -> bool {
    let map = breaker_map().lock().unwrap();
    match map.get(plugin_id) {
        Some(b) => match b.open_until {
            Some(until) => Instant::now() >= until,
            None => true,
        },
        None => true,
    }
}

fn breaker_record_failure(plugin_id: &str) {
    let mut map = breaker_map().lock().unwrap();
    let entry = map.entry(plugin_id.to_string()).or_insert(Breaker {
        consecutive_failures: 0,
        open_until: None,
    });
    entry.consecutive_failures += 1;
    if entry.consecutive_failures >= BREAKER_THRESHOLD {
        entry.open_until = Some(Instant::now() + BREAKER_COOLDOWN);
        entry.consecutive_failures = 0;
    }
}

fn breaker_record_success(plugin_id: &str) {
    breaker_map().lock().unwrap().remove(plugin_id);
}

// ----- concurrency slot (provider calls have their own small
// frame so a burst of searches cannot starve the host) -----

struct QuerySlot;

impl QuerySlot {
    fn acquire() -> Option<QuerySlot> {
        if ACTIVE_QUERIES.fetch_add(1, Ordering::SeqCst) >= MAX_CONCURRENT_QUERIES {
            ACTIVE_QUERIES.fetch_sub(1, Ordering::SeqCst);
            None
        } else {
            Some(QuerySlot)
        }
    }
}

impl Drop for QuerySlot {
    fn drop(&mut self) {
        ACTIVE_QUERIES.fetch_sub(1, Ordering::SeqCst);
    }
}

// ----- minimal recursive JSON parser (provider responses are
// nested, unlike the flat API request bodies; modeled on
// holidays.rs, no external crate) -----

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_arr(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Arr(items) => Some(items),
            _ => None,
        }
    }
    fn as_num(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> JsonParser<'a> {
    fn parse(text: &'a [u8]) -> Result<Json, String> {
        let mut p = JsonParser { b: text, i: 0 };
        let v = p.value()?;
        p.ws();
        if p.i != p.b.len() {
            return Err("trailing data after JSON value".to_string());
        }
        Ok(v)
    }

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
        match self.peek().ok_or("unexpected end of JSON")? {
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
                        _ => return Err("object key must be a string".to_string()),
                    };
                    if self.peek() != Some(b':') {
                        return Err("expected ':' in object".to_string());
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
                        _ => return Err("expected ',' or '}' in object".to_string()),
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
                        _ => return Err("expected ',' or ']' in array".to_string()),
                    }
                }
            }
            b'"' => Ok(Json::Str(self.string()?)),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'n' => self.literal("null", Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            c => Err(format!("unexpected byte 0x{c:02x} in JSON")),
        }
    }

    fn literal(&mut self, word: &str, val: Json) -> Result<Json, String> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(val)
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
        let text = std::str::from_utf8(&self.b[start..self.i])
            .map_err(|_| "invalid number".to_string())?;
        text.parse::<f64>()
            .map(Json::Num)
            .map_err(|_| format!("invalid number: {text}"))
    }

    fn string(&mut self) -> Result<String, String> {
        // self.b[self.i] == '"'
        self.i += 1;
        let mut out = String::new();
        loop {
            let b = *self.b.get(self.i).ok_or("unterminated string")?;
            self.i += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = *self.b.get(self.i).ok_or("unterminated escape")?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self
                                .b
                                .get(self.i..self.i + 4)
                                .ok_or("short \\u escape")?;
                            let code = u32::from_str_radix(
                                std::str::from_utf8(hex).map_err(|_| "bad \\u escape")?,
                                16,
                            )
                            .map_err(|_| "bad \\u escape")?;
                            self.i += 4;
                            if (0xD800..0xDC00).contains(&code) {
                                // Try to combine a following low surrogate.
                                let save = self.i;
                                if self.b.get(self.i..self.i + 2) == Some(b"\\u") {
                                    if let Some(hex2) = self.b.get(self.i + 2..self.i + 6) {
                                        if let Ok(lo) = u32::from_str_radix(
                                            std::str::from_utf8(hex2).unwrap_or(""),
                                            16,
                                        ) {
                                            if (0xDC00..0xE000).contains(&lo) {
                                                let c = 0x10000
                                                    + ((code - 0xD800) << 10)
                                                    + (lo - 0xDC00);
                                                out.push(
                                                    char::from_u32(c).unwrap_or('\u{fffd}'),
                                                );
                                                self.i += 6;
                                                continue;
                                            }
                                        }
                                    }
                                }
                                self.i = save;
                                out.push('\u{fffd}');
                            } else {
                                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                            }
                        }
                        _ => return Err("invalid escape".to_string()),
                    }
                }
                _ => {
                    // Copy the full UTF-8 character.
                    let len = if b < 0x80 {
                        1
                    } else if b >> 5 == 0b110 {
                        2
                    } else if b >> 4 == 0b1110 {
                        3
                    } else {
                        4
                    };
                    if len == 1 {
                        out.push(b as char);
                    } else {
                        let start = self.i - 1;
                        let end = start + len;
                        let slice = self
                            .b
                            .get(start..end)
                            .ok_or("truncated UTF-8 in string")?;
                        out.push_str(
                            std::str::from_utf8(slice)
                                .map_err(|_| "invalid UTF-8 in string")?,
                        );
                        self.i = end;
                    }
                }
            }
        }
    }
}

// ----- provider response model -----

#[derive(Debug, Clone)]
pub struct SymbolHit {
    pub path: String,
    pub line: i64,
    pub kind: String,
    pub name: String,
    pub signature: String,
    pub scope: String,
}

#[derive(Debug, Clone)]
pub struct ProviderAnswer {
    pub plugin_id: String,
    pub plugin_name: String,
    /// Effective accuracy ("exact" only on an explicit declaration).
    pub exact: bool,
    pub hits: Vec<SymbolHit>,
    pub total: usize,
    pub truncated: bool,
    pub index_sha: Option<String>,
    pub index_built_at: Option<i64>,
    pub accuracy_note: Option<String>,
}

/// A result path is only ever turned into a blob link by the host,
/// so it must be a plain relative path inside the repository.
fn sanitize_rel_path(p: &str) -> Option<String> {
    if p.is_empty() || p.starts_with('/') || p.contains('\\') {
        return None;
    }
    if p.split('/').any(|c| c.is_empty() || c == ".." || c == ".") {
        return None;
    }
    Some(p.to_string())
}

fn parse_provider_response(bytes: &[u8], limit: usize) -> Result<ProviderAnswer, String> {
    let root = JsonParser::parse(bytes)?;
    let version = root.get("version").and_then(|v| v.as_num());
    if version != Some(1.0) {
        return Err("response version is not 1".to_string());
    }
    let results = root
        .get("results")
        .and_then(|v| v.as_arr())
        .ok_or("response has no results array")?;
    let mut hits: Vec<SymbolHit> = Vec::new();
    for item in results {
        let Some(path) = item
            .get("path")
            .and_then(|v| v.as_str())
            .and_then(sanitize_rel_path)
        else {
            continue; // unusable entry: no safe link can be built
        };
        let Some(line_f) = item.get("line").and_then(|v| v.as_num()) else {
            continue;
        };
        if line_f < 1.0 || line_f.fract() != 0.0 || line_f > 1e9 {
            continue;
        }
        let text_of = |key: &str| {
            item.get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .take(300)
                .collect::<String>()
        };
        hits.push(SymbolHit {
            path,
            line: line_f as i64,
            kind: text_of("kind"),
            name: text_of("name"),
            signature: text_of("signature"),
            scope: text_of("scope"),
        });
    }
    let reported_total = root
        .get("total")
        .and_then(|v| v.as_num())
        .filter(|n| *n >= 0.0)
        .map(|n| n as usize);
    let total = reported_total
        .unwrap_or(hits.len())
        .max(hits.len());
    let reported_truncated = root
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // Truncated if the plugin says so, if its total exceeds what it
    // sent, or (after the host-side cap below) exceeds what is kept.
    let truncated = reported_truncated || total > hits.len();
    hits.truncate(limit);
    let truncated = truncated || total > hits.len();
    let (index_sha, index_built_at) = match root.get("index") {
        Some(idx) => (
            idx.get("sha")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
            idx.get("built_at")
                .and_then(|v| v.as_num())
                .map(|n| n as i64),
        ),
        None => (None, None),
    };
    let accuracy_note = root
        .get("accuracy_note")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.chars().take(500).collect::<String>());
    Ok(ProviderAnswer {
        plugin_id: String::new(), // filled in by the caller
        plugin_name: String::new(),
        exact: false,
        hits,
        total,
        truncated,
        index_sha,
        index_built_at,
        accuracy_note,
    })
}

// ----- provider transports (the delivery plumbing, reused with a
// read-back channel and the tighter query bounds) -----

fn query_command(
    m: &Manifest,
    capability: &str,
    project_key: &str,
    payload: &str,
) -> Result<Vec<u8>, String> {
    let argv: Vec<&str> = m
        .command
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    if argv.is_empty() {
        return Err("empty command".to_string());
    }
    let path_env =
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..])
        .current_dir(&m.dir)
        .env_clear()
        .env("PATH", path_env)
        .env("LANG", "C.UTF-8")
        .env("OKUNINUSHI_QUERY", capability)
        .env("OKUNINUSHI_PLUGIN_ID", &m.id)
        .env("OKUNINUSHI_PROJECT_KEY", project_key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let body = payload.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&body);
            let _ = stdin.flush();
        });
    }
    let out_thread = spawn_drain_counted(child.stdout.take(), QUERY_MAX_RESPONSE_BYTES);
    let err_thread = spawn_drain(child.stderr.take());
    let timeout = query_timeout();
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("wait failed: {e}")),
        }
    };
    let (stdout_bytes, stdout_total) = out_thread.join().unwrap_or_default();
    let stderr_bytes = err_thread.join().unwrap_or_default();
    match status {
        None => Err(format!(
            "timeout after {}s; process killed",
            timeout.as_secs()
        )),
        Some(s) if !s.success() => {
            let tail = String::from_utf8_lossy(&stderr_bytes);
            let tail: String = tail.trim().chars().take(200).collect();
            if tail.is_empty() {
                Err(format!("exit status {s}"))
            } else {
                Err(format!("exit status {s}: {tail}"))
            }
        }
        Some(_) => {
            if stdout_total > QUERY_MAX_RESPONSE_BYTES {
                Err(format!(
                    "response exceeds {} bytes",
                    QUERY_MAX_RESPONSE_BYTES
                ))
            } else {
                Ok(stdout_bytes)
            }
        }
    }
}

fn query_http(
    endpoint: &str,
    capability: &str,
    plugin_id: &str,
    payload: &str,
) -> Result<Vec<u8>, String> {
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return Err("only http:// endpoints are supported".to_string());
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(p) => (h.to_string(), p),
            Err(_) => return Err(format!("invalid endpoint port: {authority}")),
        },
        None => (authority.to_string(), 80),
    };
    // Same SSRF guard as delivery: resolve first, refuse link-local,
    // connect to the checked address.
    let addrs: Vec<std::net::SocketAddr> = match (host.as_str(), port).to_socket_addrs_safe() {
        Ok(a) => a,
        Err(e) => return Err(format!("endpoint resolution failed: {e}")),
    };
    if addrs.is_empty() {
        return Err("endpoint resolution returned no addresses".to_string());
    }
    if addrs.iter().any(|a| is_link_local(&a.ip())) {
        return Err("refused: endpoint resolves to a link-local address".to_string());
    }
    let timeout = query_timeout();
    let connect_timeout = HTTP_CONNECT_TIMEOUT.min(timeout);
    let mut stream = TcpStream::connect_timeout(&addrs[0], connect_timeout)
        .map_err(|e| format!("connect failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         Content-Type: application/json\r\n\
         X-Okuninushi-Query: {capability}\r\n\
         X-Okuninushi-Plugin: {plugin_id}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write failed: {e}"))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut limited = stream.take((QUERY_MAX_RESPONSE_BYTES + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("read failed: {e}"))?;
    if buf.len() > QUERY_MAX_RESPONSE_BYTES {
        return Err(format!(
            "response exceeds {} bytes",
            QUERY_MAX_RESPONSE_BYTES
        ));
    }
    let text = String::from_utf8_lossy(&buf);
    let mut parts = text.splitn(2, "\r\n\r\n");
    let head = parts.next().unwrap_or("");
    let status: Option<u32> = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok());
    match status {
        Some(code) if (200..300).contains(&code) => {
            Ok(parts.next().unwrap_or("").as_bytes().to_vec())
        }
        Some(code) => Err(format!("HTTP {code}")),
        None => Err("no HTTP response".to_string()),
    }
}

fn run_query(
    m: &Manifest,
    capability: &str,
    project_key: &str,
    payload: &str,
) -> Result<Vec<u8>, String> {
    if let Some(endpoint) = &m.endpoint {
        query_http(endpoint, capability, &m.id, payload)
    } else if m.command.is_some() {
        query_command(m, capability, project_key, payload)
    } else {
        Err("manifest has neither endpoint nor command".to_string())
    }
}

// ----- the query entry point -----

/// Ask the project's `code.symbols` provider for definition
/// candidates. Returns None for every "no answer" situation (no
/// provider, breaker open, all slots busy, any failure) — callers
/// simply render their own results alone. Failures are audited and
/// feed the circuit breaker.
pub fn query_symbols(
    state: &AppState,
    project: &Project,
    repo_name: &str,
    ref_name: &str,
    sha: &str,
    text: &str,
) -> Option<ProviderAnswer> {
    let (manifest, payload) = {
        let conn = state.db.lock().ok()?;
        let m = find_provider(state, &conn, project.id, CAPABILITY_SYMBOLS)?;
        let stored: HashMap<String, String> =
            db::plugin_setting_values(&conn, project.id, &m.id)
                .unwrap_or_default()
                .into_iter()
                .collect();
        let payload = format!(
            "{{\"query\":{},\"version\":1,\
             \"project\":{{\"id\":{},\"key\":{},\"name\":{}}},\
             \"repository\":{{\"name\":{},\"ref\":{},\"sha\":{}}},\
             \"params\":{{\"text\":{},\"mode\":\"definition\",\"limit\":{}}},\
             \"settings\":{}}}",
            jstr(CAPABILITY_SYMBOLS),
            project.id,
            jstr(&project.key),
            jstr(&project.name),
            jstr(repo_name),
            jstr(ref_name),
            jstr(sha),
            jstr(text),
            QUERY_RESULT_LIMIT,
            settings_json(&m, &stored),
        );
        (m, payload)
    };
    if !breaker_allows(&manifest.id) {
        return None;
    }
    let _slot = QuerySlot::acquire()?;
    let outcome = run_query(&manifest, CAPABILITY_SYMBOLS, &project.key, &payload)
        .and_then(|bytes| parse_provider_response(&bytes, QUERY_RESULT_LIMIT));
    match outcome {
        Ok(mut answer) => {
            breaker_record_success(&manifest.id);
            answer.plugin_id = manifest.id.clone();
            answer.plugin_name = manifest.name.clone();
            answer.exact = manifest.accuracy() == "exact";
            Some(answer)
        }
        Err(detail) => {
            breaker_record_failure(&manifest.id);
            if let Ok(conn) = state.db.lock() {
                let _ = db::log_plugin_delivery(
                    &conn,
                    Some(project.id),
                    &manifest.id,
                    QUERY_EVENT_LABEL,
                    false,
                    &detail,
                );
            }
            None
        }
    }
}

// ----- code search section (rendered by web::code_search_page) -----

/// The provider section of the code search page, kept visually and
/// structurally separate from the host's own grep results. Display
/// honesty is a host invariant (design doc section 4): the plugin
/// name is in the heading, a heuristic provider always carries the
/// host's fixed caution note (the plugin's own accuracy_note can
/// only add to it, never replace it), index freshness is compared
/// against the searched commit, and counts/caps are always shown.
/// Returns "" when there is no answer.
pub fn symbols_section(
    state: &AppState,
    project: &Project,
    key: &str,
    repo_name: &str,
    ref_name: &str,
    sha: &str,
    text: &str,
    lang: &str,
) -> String {
    let Some(answer) = query_symbols(state, project, repo_name, ref_name, sha, text) else {
        return String::new();
    };
    let t = |k: &str| crate::i18n::t(lang, k);
    let mut out = String::new();
    out.push_str(&format!(
        "<h3>{}</h3>",
        crate::i18n::tf(
            lang,
            "code_search.provider.title",
            &[("name", &crate::web::esc(&answer.plugin_name))],
        )
    ));
    if !answer.exact {
        out.push_str(&format!(
            "<p class=\"warn\">{}</p>",
            t("code_search.provider.heuristic_note")
        ));
    }
    if let Some(note) = &answer.accuracy_note {
        out.push_str(&format!("<p>{}</p>", crate::web::esc(note)));
    }
    match &answer.index_sha {
        Some(index_sha) => {
            if index_sha != sha {
                out.push_str(&format!(
                    "<p class=\"muted\">{}</p>",
                    crate::i18n::tf(
                        lang,
                        "code_search.provider.index_stale",
                        &[
                            ("index", &crate::web::esc(&short_sha(index_sha))),
                            ("target", &crate::web::esc(&short_sha(sha))),
                        ],
                    )
                ));
            } else if let Some(built_at) = answer.index_built_at {
                out.push_str(&format!(
                    "<p class=\"muted\">{}</p>",
                    crate::i18n::tf(
                        lang,
                        "code_search.provider.index_fresh",
                        &[("date", &crate::web::fmt_ts(built_at))],
                    )
                ));
            } else {
                out.push_str(&format!(
                    "<p class=\"muted\">{}</p>",
                    t("code_search.provider.index_same")
                ));
            }
        }
        None => {
            out.push_str(&format!(
                "<p class=\"muted\">{}</p>",
                t("code_search.provider.index_unknown")
            ));
        }
    }
    out.push_str(&format!(
        "<p class=\"muted\">{}{}</p>",
        crate::i18n::tf(
            lang,
            "code_search.total",
            &[("count", &answer.total.to_string())],
        ),
        if answer.truncated {
            format!(
                " · {}",
                crate::i18n::tf(
                    lang,
                    "code_search.showing",
                    &[("shown", &answer.hits.len().to_string())],
                )
            )
        } else {
            String::new()
        }
    ));
    if answer.hits.is_empty() {
        out.push_str(&format!(
            "<p>{}</p>",
            t("code_search.provider.none")
        ));
        return out;
    }
    out.push_str("<table class=\"list\"><tr><th>");
    out.push_str(&t("code_search.path"));
    out.push_str("</th><th>");
    out.push_str(&t("code_search.line"));
    out.push_str("</th><th>");
    out.push_str(&t("code_search.provider.definition"));
    out.push_str("</th></tr>");
    for hit in &answer.hits {
        // Links are always built by the host from the sanitized
        // path and the resolved commit — never by the plugin.
        let link = format!(
            "/{}/{}/blob?ref={}&path={}#L{}",
            crate::web::esc(key),
            crate::web::esc(repo_name),
            crate::web::esc(sha),
            crate::web::url_encode(&hit.path, true),
            hit.line
        );
        let mut desc = String::new();
        if !hit.kind.is_empty() {
            desc.push_str(&format!(
                "<span class=\"muted\">{}</span> ",
                crate::web::esc(&hit.kind)
            ));
        }
        if !hit.name.is_empty() {
            desc.push_str(&format!("<code>{}</code>", crate::web::esc(&hit.name)));
        }
        if !hit.signature.is_empty() {
            desc.push_str(&format!(" {}", crate::web::esc(&hit.signature)));
        }
        if !hit.scope.is_empty() {
            desc.push_str(&format!(
                " <span class=\"muted\">{}</span>",
                crate::web::esc(&hit.scope)
            ));
        }
        out.push_str(&format!(
            "<tr><td><a href=\"{}\">{}</a></td><td>{}</td><td>{}</td></tr>",
            link,
            crate::web::esc(&hit.path),
            hit.line,
            desc
        ));
    }
    out.push_str("</table>");
    out
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(10).collect()
}

// ---------- site administration: provider approval ----------
//
// Providers need two-stage enablement (design doc section 5):
// a site administrator allows the plugin site-wide here, and only
// then can a project enable it. Approval changes are audited in
// plugin_audit with project_id 0 (the site-level sentinel).

pub async fn admin_plugins_page(state: AppState, req: kunitokotachi::Request) -> kunitokotachi::Response {
    let user = match crate::web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    if !user.is_admin {
        return crate::web::forbidden();
    }
    let lang = &user.locale;
    let csrf = crate::futsunushi::csrf_token(&req.headers);
    let t = |k: &str| crate::i18n::t(lang, k);
    let manifests = load_manifests(&state);
    let mut body = crate::web::root_crumbs(
        lang,
        vec![(t("nav.admin_plugins"), "/admin/plugins".to_string())],
    );
    body.push_str(&format!("<h1>{}</h1>", t("admin.plugins.title")));
    body.push_str(&format!("<p>{}</p>", t("admin.plugins.intro")));
    if manifests.is_empty() {
        body.push_str(&format!("<p>{}</p>", t("plugins.none")));
    } else {
        body.push_str("<table class=\"list\"><tr><th>");
        body.push_str(&t("admin.plugins.plugin"));
        body.push_str("</th><th>");
        body.push_str(&t("plugins.hooks"));
        body.push_str("</th><th>");
        body.push_str(&t("admin.plugins.provides"));
        body.push_str("</th><th>");
        body.push_str(&t("admin.plugins.accuracy"));
        body.push_str("</th><th>");
        body.push_str(&t("admin.plugins.allowed"));
        body.push_str("</th></tr>");
        let conn = state.db.lock().ok();
        for m in &manifests {
            let allowed = conn
                .as_ref()
                .map(|c| provider_site_allowed(c, &m.id))
                .unwrap_or(false);
            body.push_str("<tr><td>");
            body.push_str(&crate::web::esc(&m.name));
            body.push_str(&format!(
                " <span class=\"muted\">{} · v{}</span>",
                crate::web::esc(&m.id),
                crate::web::esc(&m.version)
            ));
            body.push_str("</td><td>");
            body.push_str(&crate::web::esc(&m.hooks.join(", ")));
            body.push_str("</td><td>");
            if m.is_provider() {
                body.push_str(&crate::web::esc(&m.provides.join(", ")));
            } else {
                body.push_str("—");
            }
            body.push_str("</td><td>");
            if m.is_provider() {
                body.push_str(&t(if m.accuracy() == "exact" {
                    "admin.plugins.accuracy.exact"
                } else {
                    "admin.plugins.accuracy.heuristic"
                }));
            } else {
                body.push_str("—");
            }
            body.push_str("</td><td>");
            if m.is_provider() {
                body.push_str(&format!(
                    "<form method=\"post\" action=\"/admin/plugins\">\
                     {}\
                     <input type=\"hidden\" name=\"plugin_id\" value=\"{}\">\
                     <label><input type=\"checkbox\" name=\"allowed\" value=\"1\"{}> {}</label> \
                     <button type=\"submit\">{}</button></form>",
                    crate::web::csrf_field(&csrf),
                    crate::web::esc(&m.id),
                    if allowed { " checked" } else { "" },
                    t("admin.plugins.allowed"),
                    t("common.save"),
                ));
            } else {
                body.push_str(&t("admin.plugins.not_provider"));
            }
            body.push_str("</td></tr>");
        }
        body.push_str("</table>");
    }
    let title = t("admin.plugins.title");
    crate::web::page(&title, Some(&user), &csrf, &body)
}

pub async fn admin_plugins_submit(state: AppState, req: kunitokotachi::Request) -> kunitokotachi::Response {
    let user = match crate::web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    if !user.is_admin {
        return crate::web::forbidden();
    }
    let form = req.form();
    if !crate::futsunushi::csrf_valid(&req.headers, &crate::web::field(&form, "csrf_token")) {
        return crate::web::forbidden();
    }
    let plugin_id = crate::web::field(&form, "plugin_id");
    let allowed = crate::web::field(&form, "allowed") == "1";
    // Only actual provider plugins can be approved; anything else
    // is ignored (the page never offers the toggle for them).
    if load_manifests(&state)
        .iter()
        .any(|m| m.id == plugin_id && m.is_provider())
    {
        if let Ok(conn) = state.db.lock() {
            let _ = set_provider_site_allowed(&conn, &plugin_id, allowed);
            let _ = db::log_plugin_audit(
                &conn,
                0, // site-level sentinel
                &plugin_id,
                if allowed {
                    "provider_allowed"
                } else {
                    "provider_disallowed"
                },
                user.id,
                "",
            );
        }
    }
    crate::web::redirect("/admin/plugins")
}

// ---------- project settings UI ----------

/// Render the per-plugin enable/settings forms for the project page
/// (admin only; the caller checks the role). Values shown are the
/// project's stored settings or the manifest defaults.
pub fn settings_section(
    state: &AppState,
    project: &Project,
    lang: &str,
    csrf: &str,
) -> String {
    use crate::i18n;
    use crate::web::{csrf_field, esc};
    let manifests = load_manifests(state);
    let mut out = format!("<h2>{}</h2>", i18n::t(lang, "project.plugins"));
    if manifests.is_empty() {
        out.push_str(&format!("<p>{}</p>", i18n::t(lang, "plugins.none")));
        return out;
    }
    let conn = match state.db.lock() {
        Ok(c) => c,
        Err(_) => return out,
    };
    for m in &manifests {
        let enabled = db::plugin_enabled(&conn, project.id, &m.id).unwrap_or(false);
        let stored: HashMap<String, String> =
            db::plugin_setting_values(&conn, project.id, &m.id)
                .unwrap_or_default()
                .into_iter()
                .collect();
        let mut fields = String::new();
        for s in &m.settings {
            let value = stored
                .get(&s.key)
                .cloned()
                .unwrap_or_else(|| s.default.clone());
            let name = format!("setting_{}", s.key);
            let input = match s.ty.as_str() {
                "bool" => {
                    let checked = if matches!(value.as_str(), "true" | "1" | "on") {
                        " checked"
                    } else {
                        ""
                    };
                    format!("<input type=\"checkbox\" name=\"{name}\"{checked}>")
                }
                "number" => format!(
                    "<input type=\"number\" step=\"any\" name=\"{name}\" value=\"{}\">",
                    esc(&value)
                ),
                "text" => format!(
                    "<textarea name=\"{name}\" rows=\"3\" cols=\"50\">{}</textarea>",
                    esc(&value)
                ),
                _ => format!("<input name=\"{name}\" value=\"{}\">", esc(&value)),
            };
            fields.push_str(&format!(
                "<p><label>{} {}</label></p>",
                esc(&s.label),
                input
            ));
        }
        let version = if m.version.is_empty() {
            String::new()
        } else {
            format!(" v{}", esc(&m.version))
        };
        let author = if m.author.is_empty() {
            String::new()
        } else {
            format!(" （{}）", esc(&m.author))
        };
        let desc = if m.description.is_empty() {
            String::new()
        } else {
            format!("<br>{}", esc(&m.description))
        };
        let checked = if enabled { " checked" } else { "" };
        // Provider plugins: show the capability and the
        // effective accuracy, and gate the enable checkbox on the
        // site administrator's approval (two-stage enablement). The
        // POST handler enforces the same gate server-side.
        let mut provider_bits = String::new();
        let mut enable_disabled = "";
        if m.is_provider() {
            provider_bits.push_str(&format!(
                "<p>{}: {} · {}: {}</p>",
                i18n::t(lang, "plugins.provides"),
                esc(&m.provides.join(", ")),
                i18n::t(lang, "plugins.accuracy"),
                i18n::t(
                    lang,
                    if m.accuracy() == "exact" {
                        "admin.plugins.accuracy.exact"
                    } else {
                        "admin.plugins.accuracy.heuristic"
                    },
                ),
            ));
            if !provider_site_allowed(&conn, &m.id) {
                enable_disabled = " disabled";
                provider_bits.push_str(&format!(
                    "<p class=\"warn\">{}</p>",
                    i18n::t(lang, "plugins.provider_not_approved")
                ));
            }
        }
        out.push_str(&format!(
            "<form method=\"post\" action=\"/{}/plugins\">{}\
             <input type=\"hidden\" name=\"plugin_id\" value=\"{}\">\
             <p><strong>{}</strong>{}{}{}</p>\
             <p>{}: {}</p>{}{}\
             <p><label><input type=\"checkbox\" name=\"enabled\"{}{}> {}</label> \
             <button type=\"submit\">{}</button></p></form>",
            esc(&project.key),
            csrf_field(csrf),
            esc(&m.id),
            esc(&m.name),
            version,
            author,
            desc,
            i18n::t(lang, "plugins.hooks"),
            esc(&m.hooks.join(", ")),
            provider_bits,
            fields,
            checked,
            enable_disabled,
            i18n::t(lang, "plugins.enable"),
            i18n::t(lang, "common.save"),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parses_provides_and_accuracy() {
        let m = parse_manifest(
            "id: sym\nname: Sym\nprovides: code.symbols\naccuracy: exact\ncommand: python3 h.py\n",
        )
        .unwrap();
        assert!(m.is_provider());
        assert!(m.provides_capability(CAPABILITY_SYMBOLS));
        assert_eq!(m.accuracy(), "exact");
    }

    #[test]
    fn manifest_provides_block_style() {
        let m = parse_manifest("id: sym\nprovides:\n  - code.symbols\ncommand: python3 h.py\n").unwrap();
        assert_eq!(m.provides, vec!["code.symbols".to_string()]);
    }

    #[test]
    fn manifest_missing_accuracy_is_heuristic_not_invalid() {
        // The design called a missing declaration invalid; the
        // implemented rule normalizes instead — missing or unknown
        // values fall back to heuristic so the caution note shows.
        let m = parse_manifest("id: sym\nprovides: code.symbols\ncommand: python3 h.py\n").unwrap();
        assert_eq!(m.accuracy(), "heuristic");
        let m2 = parse_manifest("id: sym\nprovides: code.symbols\naccuracy: fuzzy\ncommand: python3 h.py\n").unwrap();
        assert_eq!(m2.accuracy(), "heuristic");
    }

    #[test]
    fn event_only_manifest_is_not_a_provider() {
        let m = parse_manifest("id: log\nhooks: issue.created\ncommand: python3 h.py\n").unwrap();
        assert!(!m.is_provider());
        assert_eq!(m.accuracy(), "heuristic");
    }

    #[test]
    fn provider_response_parses_and_caps() {
        let body = br#"{"version":1,"results":[
            {"path":"src/main.rs","line":42,"kind":"function","name":"main"},
            {"path":"../escape.rs","line":1},
            {"path":"/abs.rs","line":1},
            {"path":"ok.rs","line":0}
        ],"total":9,"truncated":false,
         "index":{"sha":"abc123","built_at":1700000000}}"#;
        let ans = parse_provider_response(body, 50).unwrap();
        // Only the one well-formed, safely-linkable entry survives.
        assert_eq!(ans.hits.len(), 1);
        assert_eq!(ans.hits[0].path, "src/main.rs");
        assert_eq!(ans.hits[0].line, 42);
        assert_eq!(ans.total, 9);
        assert!(ans.truncated); // total exceeds what was returned
        assert_eq!(ans.index_sha.as_deref(), Some("abc123"));
        assert_eq!(ans.index_built_at, Some(1700000000));
    }

    #[test]
    fn provider_response_rejects_wrong_version() {
        let err = parse_provider_response(br#"{"version":2,"results":[]}"#, 50).unwrap_err();
        assert!(err.contains("version"), "{err}");
    }

    #[test]
    fn provider_response_rejects_garbage() {
        assert!(parse_provider_response(b"not json", 50).is_err());
        assert!(parse_provider_response(br#"{"version":1}"#, 50).is_err());
    }

    #[test]
    fn provider_response_limit_is_enforced() {
        let mut results = String::new();
        for i in 0..10 {
            if i > 0 {
                results.push(',');
            }
            results.push_str(&format!("{{\"path\":\"f{i}.rs\",\"line\":1}}"));
        }
        let body = format!("{{\"version\":1,\"results\":[{results}],\"total\":10}}");
        let ans = parse_provider_response(body.as_bytes(), 3).unwrap();
        assert_eq!(ans.hits.len(), 3);
        assert!(ans.truncated);
    }

    #[test]
    fn json_parser_handles_nesting_and_escapes() {
        let v = JsonParser::parse(
            "{\"a\":[1,2.5,\"x\\ny\",\"é\"],\"b\":{\"c\":true}}".as_bytes(),
        )
        .unwrap();
        let arr = v.get("a").and_then(|x| x.as_arr()).unwrap();
        assert_eq!(arr.len(), 4);
        assert_eq!(arr[2].as_str(), Some("x\ny"));
        assert_eq!(
            v.get("b").and_then(|b| b.get("c")).and_then(|c| c.as_bool()),
            Some(true)
        );
    }
}
