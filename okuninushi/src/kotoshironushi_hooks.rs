//! Webhooks send project events to subscribed endpoints using
//! Gitea-style delivery:
//!
//! - Subscriptions live per project, plus site-default rows
//!   (project_id = 0) that are copied into each new project.
//! - Every delivery gets a UUID (`X-Okuninushi-Delivery`), the event
//!   name is two-level (`X-Okuninushi-Event`, e.g. `issue.created`),
//!   and when a secret is set the raw body is signed with
//!   HMAC-SHA256 (`X-Okuninushi-Signature-256: sha256=<hex>`).
//! - Delivery is asynchronous: events queue to a single dispatcher
//!   thread, so request handling never waits on a receiver. Each
//!   attempt is logged (status, response code, duration) and can be
//!   re-sent from the settings UI. There is deliberately no
//!   automatic retry (Gitea makes the same call; the log + manual
//!   redelivery covers the personal-use case).
//! - SSRF guard follows the plugin baseline (DESIGN.md 5.8): the
//!   host is resolved first and any link-local result
//!   (169.254.0.0/16, fe80::/10 — cloud metadata) refuses the
//!   delivery; curl is then pinned to a checked address with
//!   `--resolve`, so the name is not re-resolved. Private and
//!   loopback addresses are allowed, as with plugin endpoints:
//!   pointing a webhook at a LAN/Tailscale receiver is the primary
//!   use case, and subscriptions are an admin-only surface.
//! - The HTTP client is the curl subprocess — the same dependency-
//!   free choice as the holiday fetch — which covers
//!   both http and https. Redirects are not followed.
//!
//! Event payloads carry only business data: no API tokens, no
//! password hashes, no session material, ever (same rule as the
//! plugin events).

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::db::{self, Webhook};
use crate::AppState;

/// Event names a webhook can subscribe to (the settings UI renders
/// one checkbox per name).
pub const EVENT_NAMES: &[&str] = &[
    "issue.created",
    "issue.updated",
    "pull_request.created",
    "pull_request.merged",
    "push",
    "ci.completed",
];

const DELIVERY_TIMEOUT_SECS: &str = "10";
/// Stored error / response texts are capped so a hostile or broken
/// receiver cannot grow the delivery log without bound.
const MAX_ERROR_CHARS: usize = 300;

// ---------- events ----------

/// One event to fan out to webhooks. Mirrors sarutahiko::Event: ids
/// only; the dispatcher loads the current entity state from the DB
/// when it builds the payload, and `emit` never touches the DB.
#[derive(Debug, Clone)]
pub struct Event {
    /// Webhook event name, e.g. "issue.created".
    pub kind: &'static str,
    pub project_id: i64,
    pub actor_id: i64,
    pub issue_id: Option<i64>,
    pub pr_id: Option<i64>,
    pub repo_id: Option<i64>,
    pub pipeline_id: Option<i64>,
    /// Changed ref names for push events.
    pub refs: Vec<String>,
    /// (sha, message) pairs for push events.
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
            pipeline_id: None,
            refs: Vec::new(),
            commits: Vec::new(),
        }
    }

    pub fn issue(
        kind: &'static str,
        project_id: i64,
        actor_id: i64,
        issue_id: i64,
    ) -> Event {
        let mut ev = Event::base(kind, project_id, actor_id);
        ev.issue_id = Some(issue_id);
        ev
    }

    pub fn pull(
        kind: &'static str,
        project_id: i64,
        actor_id: i64,
        pr_id: i64,
    ) -> Event {
        let mut ev = Event::base(kind, project_id, actor_id);
        ev.pr_id = Some(pr_id);
        ev
    }

    pub fn push(
        project_id: i64,
        actor_id: i64,
        repo_id: i64,
        refs: Vec<String>,
        commits: Vec<(String, String)>,
    ) -> Event {
        let mut ev = Event::base("push", project_id, actor_id);
        ev.repo_id = Some(repo_id);
        ev.refs = refs;
        ev.commits = commits;
        ev
    }

    pub fn ci(project_id: i64, actor_id: i64, pipeline_id: i64) -> Event {
        let mut ev = Event::base("ci.completed", project_id, actor_id);
        ev.pipeline_id = Some(pipeline_id);
        ev
    }
}

static SENDER: OnceLock<Mutex<mpsc::Sender<Event>>> = OnceLock::new();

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

/// Queue an event for webhook delivery. Fire-and-forget.
pub fn emit(ev: Event) {
    if let Some(tx) = SENDER.get() {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(ev);
        }
    }
}

/// Deliver an event synchronously, in the calling process. Used by
/// the short-lived SSH shell, whose process exits right after the
/// push (the same reason plugins have dispatch_now).
pub fn dispatch_now(state: &AppState, ev: &Event) {
    dispatch(state, ev);
}

// ---------- dispatch ----------

fn dispatch(state: &AppState, ev: &Event) {
    let hooks: Vec<Webhook> = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        db::list_webhooks(&conn, ev.project_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|h| h.active && h.subscribes(ev.kind))
            .collect()
    };
    for hook in &hooks {
        let uuid = new_uuid();
        let payload = build_payload(state, ev, hook, &uuid);
        deliver_and_log(state, hook, &uuid, ev.kind, &payload);
    }
}

/// Queue a test ("ping") delivery for one webhook, through the same
/// logging path as real events. Called from the settings UI; runs
/// synchronously on the caller's thread (bounded by the delivery
/// timeout) so the admin sees the outcome row right away.
pub fn queue_test_delivery(state: &AppState, hook: &Webhook, actor_id: i64) {
    let ev = Event::base("ping", hook.project_id, actor_id);
    let uuid = new_uuid();
    let payload = build_payload(state, &ev, hook, &uuid);
    deliver_and_log(state, hook, &uuid, "ping", &payload);
}

/// Re-send a stored delivery: the original payload goes out again
/// under a fresh delivery UUID, as a new log row.
pub fn redeliver(state: &AppState, hook: &Webhook, original: &db::WebhookDelivery) {
    let uuid = new_uuid();
    deliver_and_log(state, hook, &uuid, &original.event, &original.payload);
}

fn deliver_and_log(
    state: &AppState,
    hook: &Webhook,
    uuid: &str,
    event: &str,
    payload: &str,
) {
    let delivery_id = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        db::create_webhook_delivery(&conn, hook.id, hook.project_id, uuid, event, payload)
            .unwrap_or(0)
    };
    let outcome = deliver_http(hook, uuid, event, payload);
    if delivery_id != 0 {
        if let Ok(conn) = state.db.lock() {
            let _ = db::finish_webhook_delivery(
                &conn,
                delivery_id,
                outcome.ok,
                outcome.response_code,
                outcome.duration_ms,
                &outcome.error,
            );
        }
    }
}

// ---------- payload ----------

fn build_payload(state: &AppState, ev: &Event, hook: &Webhook, uuid: &str) -> String {
    let conn = match state.db.lock() {
        Ok(c) => c,
        Err(_) => return "{}".to_string(),
    };
    let project = db::project_by_id(&conn, ev.project_id)
        .ok()
        .flatten();
    let project_json = match &project {
        Some(p) => format!(
            "{{\"key\":{},\"name\":{}}}",
            jstr(&p.key),
            jstr(&p.name)
        ),
        None => "null".to_string(),
    };
    let sender = db::user_by_id(&conn, ev.actor_id).ok().flatten();
    let sender_json = match &sender {
        Some(u) => format!(
            "{{\"login\":{},\"display_name\":{}}}",
            jstr(&u.login),
            jstr(&u.display_name)
        ),
        None => "null".to_string(),
    };
    let action = ev.kind.split('.').nth(1).unwrap_or("");
    let mut body = format!(
        "{{\"event\":{},\"action\":{},\"delivery\":{},\"project\":{},\"sender\":{}",
        jstr(ev.kind),
        jstr(action),
        jstr(uuid),
        project_json,
        sender_json
    );
    match ev.kind {
        "issue.created" | "issue.updated" => {
            if let Some(issue_id) = ev.issue_id {
                if let Ok(Some(issue)) = db::issue_by_id(&conn, issue_id) {
                    let tracker = db::list_trackers(&conn)
                        .unwrap_or_default()
                        .iter()
                        .find(|t| t.id == issue.tracker_id)
                        .map(|t| t.name.clone())
                        .unwrap_or_default();
                    let status = db::status_by_id(&conn, issue.status_id)
                        .ok()
                        .flatten()
                        .map(|s| s.name)
                        .unwrap_or_default();
                    let author = db::user_by_id(&conn, issue.author_id)
                        .ok()
                        .flatten()
                        .map(|u| u.login)
                        .unwrap_or_default();
                    let assignee = issue
                        .assignee_id
                        .and_then(|id| db::user_by_id(&conn, id).ok().flatten())
                        .map(|u| u.login);
                    body.push_str(&format!(
                        ",\"issue\":{{\"id\":{},\"number\":{},\"subject\":{},\
                         \"description\":{},\"tracker\":{},\"status\":{},\
                         \"priority\":{},\"author\":{},\"assignee\":{},\
                         \"created_at\":{},\"updated_at\":{}}}",
                        issue.id,
                        issue.number,
                        jstr(&issue.subject),
                        jstr(&issue.description),
                        jstr(&tracker),
                        jstr(&status),
                        issue.priority,
                        jstr(&author),
                        jopt_str(&assignee),
                        issue.created_at,
                        issue.updated_at
                    ));
                }
            }
        }
        "pull_request.created" | "pull_request.merged" => {
            if let Some(pr_id) = ev.pr_id {
                if let Ok(Some(pr)) = db::pr_by_id(&conn, pr_id) {
                    let repo = db::repo_by_id(&conn, pr.repository_id)
                        .ok()
                        .flatten();
                    let author = db::user_by_id(&conn, pr.author_id)
                        .ok()
                        .flatten()
                        .map(|u| u.login)
                        .unwrap_or_default();
                    body.push_str(&format!(
                        ",\"pull_request\":{{\"id\":{},\"number\":{},\"title\":{},\
                         \"body\":{},\"status\":{},\"source_branch\":{},\
                         \"target_branch\":{},\"author\":{}}},\"repository\":{{\"name\":{}}}",
                        pr.id,
                        pr.number,
                        jstr(&pr.title),
                        jstr(&pr.body),
                        jstr(&pr.status),
                        jstr(&pr.source_branch),
                        jstr(&pr.target_branch),
                        jstr(&author),
                        jstr(&repo.map(|r| r.name).unwrap_or_default())
                    ));
                }
            }
        }
        "push" => {
            let repo = ev
                .repo_id
                .and_then(|id| db::repo_by_id(&conn, id).ok().flatten());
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
            let refs: Vec<String> = ev.refs.iter().map(|r| jstr(r)).collect();
            body.push_str(&format!(
                ",\"repository\":{{\"name\":{}}},\"refs\":[{}],\"commits\":[{}]",
                jstr(&repo.map(|r| r.name).unwrap_or_default()),
                refs.join(","),
                commits.join(",")
            ));
        }
        "ci.completed" => {
            if let Some(pid) = ev.pipeline_id {
                if let Ok(Some(p)) = db::ci_pipeline_by_id(&conn, pid) {
                    let repo = db::repo_by_id(&conn, p.repo_id)
                        .ok()
                        .flatten();
                    body.push_str(&format!(
                        ",\"pipeline\":{{\"id\":{},\"number\":{},\"status\":{},\
                         \"event\":{},\"ref\":{},\"sha\":{},\"message\":{}}},\
                         \"repository\":{{\"name\":{}}}",
                        p.id,
                        p.number,
                        jstr(&p.status),
                        jstr(&p.event),
                        jstr(&p.ref_name),
                        jstr(&p.sha),
                        jstr(&p.message),
                        jstr(&repo.map(|r| r.name).unwrap_or_default())
                    ));
                }
            }
        }
        "ping" => {
            body.push_str(&format!(
                ",\"webhook\":{{\"id\":{},\"name\":{}}},\"message\":\"test delivery from Okuninushi\"",
                hook.id,
                jstr(&hook.name)
            ));
        }
        _ => {}
    }
    body.push('}');
    body
}

// ---------- signing ----------

/// HMAC-SHA256 (RFC 2104) over the raw payload, built on the sha2
/// crate — the same hand-rolled approach as totp.rs's HMAC-SHA1.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        key_block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let ipad: Vec<u8> = key_block.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = key_block.iter().map(|b| b ^ 0x5c).collect();
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

pub fn signature_header(secret: &str, payload: &str) -> String {
    let mac = hmac_sha256(secret.as_bytes(), payload.as_bytes());
    format!("sha256={}", hex::encode(mac))
}

// ---------- URL handling + delivery ----------

/// Save-time URL validation: http/https only, a non-empty host, and
/// no embedded credentials. Address-level SSRF checks happen at
/// delivery time (names can be re-pointed after saving).
pub fn validate_url(url: &str) -> Result<(), String> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err("url must start with http:// or https://".to_string());
    };
    if scheme != "http" && scheme != "https" {
        return Err("only http:// and https:// URLs are supported".to_string());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("url has no host".to_string());
    }
    if authority.contains('@') {
        return Err("URLs with embedded credentials are not allowed".to_string());
    }
    Ok(())
}

struct ParsedUrl {
    host: String,
    port: u16,
}

fn parse_url(url: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = url.split_once("://")?;
    let is_https = match scheme {
        "https" => true,
        "http" => false,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains('@') {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            // IPv6 literals arrive bracketed; a port after the
            // closing bracket parses here, a bare "::1" does not
            // (its last segment is not a port we can trust).
            if h.starts_with('[') && !h.ends_with(']') {
                return None;
            }
            (h.trim_matches(['[', ']']).to_string(), p.parse::<u16>().ok()?)
        }
        None => (
            authority.trim_matches(['[', ']']).to_string(),
            if is_https { 443 } else { 80 },
        ),
    };
    if host.is_empty() {
        return None;
    }
    Some(ParsedUrl { host, port })
}

/// SSRF guard (plugin baseline): link-local addresses — cloud
/// metadata endpoints — are refused.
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

struct DeliveryOutcome {
    ok: bool,
    response_code: i64,
    duration_ms: i64,
    error: String,
}

fn fail_outcome(error: String) -> DeliveryOutcome {
    DeliveryOutcome {
        ok: false,
        response_code: 0,
        duration_ms: 0,
        error: error.chars().take(MAX_ERROR_CHARS).collect(),
    }
}

fn deliver_http(hook: &Webhook, uuid: &str, event: &str, payload: &str) -> DeliveryOutcome {
    let Some(parsed) = parse_url(&hook.url) else {
        return fail_outcome(format!("invalid webhook URL: {}", hook.url));
    };
    // Resolve first and refuse link-local results (SSRF guard),
    // then pin curl to a checked address — the name is not
    // re-resolved by curl.
    use std::net::ToSocketAddrs;
    let addrs: Vec<std::net::SocketAddr> = match (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
    {
        Ok(it) => it.collect(),
        Err(e) => return fail_outcome(format!("endpoint resolution failed: {e}")),
    };
    if addrs.is_empty() {
        return fail_outcome("endpoint resolution returned no addresses".to_string());
    }
    if addrs.iter().any(|a| is_link_local(&a.ip())) {
        return fail_outcome(
            "refused: endpoint resolves to a link-local address".to_string(),
        );
    }
    // Prefer an IPv4 address for the --resolve pin (curl's pin
    // syntax is happiest there); fall back to the first address.
    let pinned = addrs
        .iter()
        .find(|a| a.is_ipv4())
        .unwrap_or(&addrs[0]);
    let resolve = format!("{}:{}:{}", parsed.host, parsed.port, pinned.ip());

    let mut cmd = Command::new("curl");
    cmd.arg("-sS")
        .arg("-o")
        .arg("/dev/null")
        .arg("-w")
        .arg("%{http_code} %{time_total}")
        .arg("--max-time")
        .arg(DELIVERY_TIMEOUT_SECS)
        .arg("--proto")
        .arg("=http,https")
        .arg("--resolve")
        .arg(&resolve)
        .arg("-X")
        .arg("POST")
        .arg("-H")
        .arg("Content-Type: application/json")
        .arg("-H")
        .arg(format!("X-Okuninushi-Event: {event}"))
        .arg("-H")
        .arg(format!("X-Okuninushi-Delivery: {uuid}"));
    if !hook.secret.is_empty() {
        cmd.arg("-H")
            .arg(format!(
                "X-Okuninushi-Signature-256: {}",
                signature_header(&hook.secret, payload)
            ));
    }
    cmd.arg("--data-binary")
        .arg("@-")
        .arg(&hook.url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return fail_outcome(format!("could not run curl: {e}")),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.as_bytes());
    }
    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => return fail_outcome(format!("curl failed: {e}")),
    };
    let duration_ms = started.elapsed().as_millis() as i64;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut parts = stdout.split_whitespace();
    let code: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        return DeliveryOutcome {
            ok: false,
            response_code: code,
            duration_ms,
            error: if msg.is_empty() {
                format!("curl exited with {}", output.status)
            } else {
                msg.chars().take(MAX_ERROR_CHARS).collect()
            },
        };
    }
    let ok = (200..300).contains(&code);
    DeliveryOutcome {
        ok,
        response_code: code,
        duration_ms,
        error: if ok {
            String::new()
        } else {
            format!("HTTP {code}")
        },
    }
}

// ---------- small helpers ----------

fn new_uuid() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant 10xx
    format!(
        "{}-{}-{}-{}-{}",
        hex::encode(&b[0..4]),
        hex::encode(&b[4..6]),
        hex::encode(&b[6..8]),
        hex::encode(&b[8..10]),
        hex::encode(&b[10..16])
    )
}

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

#[cfg(test)]
mod tests {
    use super::{hmac_sha256, signature_header, validate_url};

    #[test]
    fn hmac_matches_rfc4231_case1() {
        // RFC 4231 test case 1: key = 20 bytes of 0x0b, data "Hi There".
        let mac = hmac_sha256(&[0x0b; 20], b"Hi There");
        assert_eq!(
            hex::encode(mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn signature_header_is_prefixed_hex() {
        let h = signature_header("secret", "{}");
        assert!(h.starts_with("sha256="));
        assert_eq!(h.len(), "sha256=".len() + 64);
    }

    #[test]
    fn url_validation() {
        assert!(validate_url("https://example.com/hook").is_ok());
        assert!(validate_url("http://192.168.1.10:8080/x").is_ok());
        assert!(validate_url("ftp://example.com/").is_err());
        assert!(validate_url("example.com/no-scheme").is_err());
        assert!(validate_url("https://user:pass@example.com/").is_err());
        assert!(validate_url("https://").is_err());
    }
}
