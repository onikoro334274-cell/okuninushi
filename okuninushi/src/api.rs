//! Minimal REST API (DESIGN.md section 7) — the surface the future
//! Python AI worker will use. Supports listing, creating, reading, and updating issues.
//!
//! Authentication: `Authorization: Bearer <api token>` or HTTP Basic
//! (account password or API token as the password), same credentials as
//! the git transport. No session cookies, no CSRF (token-based only).
//! JSON is built by hand and request bodies are parsed with a small
//! flat-object parser — serde stays out of the tree by design.

use kunitokotachi::{Request, Response};
use std::collections::HashMap;

use crate::futsunushi;
use crate::db::{self, Issue, User};
use crate::AppState;

// ---------- JSON writing ----------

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

fn jopt_i64(v: &Option<i64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    }
}

fn jopt_f64(v: &Option<f64>) -> String {
    match v {
        Some(n) => format!("{n}"),
        None => "null".to_string(),
    }
}

fn api_err(status: u16, msg: &str) -> Response {
    Response::bytes(
        status,
        "application/json",
        format!("{{\"error\":{}}}", jstr(msg)).into_bytes(),
    )
}

fn api_json(status: u16, body: String) -> Response {
    Response::bytes(status, "application/json", body.into_bytes())
}

fn issue_json(conn: &db::Connection, issue: &Issue, project_key: &str) -> String {
    let tracker = db::tracker_by_id(conn, issue.tracker_id).ok().flatten();
    let status = db::status_by_id(conn, issue.status_id).ok().flatten();
    let login_of = |id: Option<i64>| -> Option<String> {
        id.and_then(|uid| db::user_by_id(conn, uid).ok().flatten().map(|u| u.login))
    };
    let parent_number = issue.parent_issue_id.and_then(|pid| {
        db::issue_by_id(conn, pid)
            .ok()
            .flatten()
            .map(|p| p.number)
    });
    format!(
        "{{\"id\":{},\"number\":{},\"project_key\":{},\"tracker_id\":{},\"tracker\":{},\
         \"status_id\":{},\"status\":{},\"subject\":{},\"description\":{},\
         \"author_id\":{},\"author\":{},\"assignee_id\":{},\"assignee\":{},\
         \"priority\":{},\"priority_label\":{},\"start_date\":{},\"due_date\":{},\
         \"estimated_hours\":{},\"spent_hours\":{},\"done_ratio\":{},\"parent_issue_id\":{},\"parent_number\":{},\
         \"created_at\":{},\"updated_at\":{}{}}}",
        issue.id,
        issue.number,
        jstr(project_key),
        issue.tracker_id,
        jopt_str(&tracker.map(|t| t.name)),
        issue.status_id,
        jopt_str(&status.map(|s| s.name)),
        jstr(&issue.subject),
        jstr(&issue.description),
        issue.author_id,
        jopt_str(&login_of(Some(issue.author_id))),
        jopt_i64(&issue.assignee_id),
        jopt_str(&login_of(issue.assignee_id)),
        issue.priority,
        jstr(db::priority_label(issue.priority)),
        jopt_str(&issue.start_date),
        jopt_str(&issue.due_date),
        jopt_f64(&issue.estimated_hours),
        db::spent_hours_for_issue(conn, issue.id).unwrap_or(0.0),
        issue.done_ratio,
        jopt_i64(&issue.parent_issue_id),
        jopt_i64(&parent_number),
        issue.created_at,
        issue.updated_at,
        crate::web::iso_field("created_at", issue.created_at)
            + &crate::web::iso_field("updated_at", issue.updated_at)
    )
}

// ---------- minimal JSON parsing (flat objects) ----------

#[derive(Debug, Clone)]
pub enum JsonVal {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && (self.bytes[self.pos] as char).is_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, b: u8) -> Option<()> {
        self.skip_ws();
        if self.peek() == Some(b) {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            let b = self.peek()?;
            self.pos += 1;
            match b {
                b'"' => return Some(out),
                b'\\' => {
                    let e = self.peek()?;
                    self.pos += 1;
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
                            let hex = self.bytes.get(self.pos..self.pos + 4)?;
                            let code = u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
                            self.pos += 4;
                            // Combine a surrogate pair if one follows.
                            if (0xD800..0xDC00).contains(&code) {
                                let save = self.pos;
                                if self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u") {
                                    if let Some(hex2) = self.bytes.get(self.pos + 2..self.pos + 6) {
                                        if let Ok(lo) = u32::from_str_radix(
                                            std::str::from_utf8(hex2).ok()?,
                                            16,
                                        ) {
                                            if (0xDC00..0xE000).contains(&lo) {
                                                let c = 0x10000
                                                    + ((code - 0xD800) << 10)
                                                    + (lo - 0xDC00);
                                                out.push(char::from_u32(c).unwrap_or('\u{fffd}'));
                                                self.pos += 6;
                                                continue;
                                            }
                                        }
                                    }
                                }
                                self.pos = save;
                                out.push('\u{fffd}');
                            } else {
                                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                            }
                        }
                        _ => return None,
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
                    let start = self.pos - 1;
                    let end = start + len;
                    let s = std::str::from_utf8(self.bytes.get(start..end)?).ok()?;
                    out.push_str(s);
                    self.pos = end;
                }
            }
        }
    }

    fn parse_value(&mut self) -> Option<JsonVal> {
        self.skip_ws();
        match self.peek()? {
            b'"' => self.parse_string().map(JsonVal::Str),
            b't' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    Some(JsonVal::Bool(true))
                } else {
                    None
                }
            }
            b'f' => {
                if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    Some(JsonVal::Bool(false))
                } else {
                    None
                }
            }
            b'n' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    Some(JsonVal::Null)
                } else {
                    None
                }
            }
            _ => {
                let start = self.pos;
                while let Some(b) = self.peek() {
                    if (b as char).is_ascii_digit() || b"-+.eE".contains(&b) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if start == self.pos {
                    return None;
                }
                std::str::from_utf8(&self.bytes[start..self.pos])
                    .ok()?
                    .parse::<f64>()
                    .ok()
                    .map(JsonVal::Num)
            }
        }
    }
}

/// Parse a flat JSON object (`{"k": "v", "n": 1, ...}`). Nested objects
/// or arrays are rejected — the issue API only needs scalars.
pub fn parse_object(body: &str) -> Option<HashMap<String, JsonVal>> {
    let mut p = Parser {
        bytes: body.as_bytes(),
        pos: 0,
    };
    p.expect(b'{')?;
    let mut map = HashMap::new();
    if p.expect(b'}').is_some() {
        return Some(map);
    }
    loop {
        p.skip_ws();
        let key = p.parse_string()?;
        p.expect(b':')?;
        let value = p.parse_value()?;
        map.insert(key, value);
        if p.expect(b',').is_some() {
            continue;
        }
        p.expect(b'}')?;
        return Some(map);
    }
}

fn get_str(map: &HashMap<String, JsonVal>, key: &str) -> Option<String> {
    match map.get(key) {
        Some(JsonVal::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn get_i64(map: &HashMap<String, JsonVal>, key: &str) -> Option<i64> {
    match map.get(key) {
        Some(JsonVal::Num(n)) => Some(*n as i64),
        _ => None,
    }
}

fn get_bool(map: &HashMap<String, JsonVal>, key: &str) -> Option<bool> {
    match map.get(key) {
        Some(JsonVal::Bool(b)) => Some(*b),
        _ => None,
    }
}

fn get_f64(map: &HashMap<String, JsonVal>, key: &str) -> Option<f64> {
    match map.get(key) {
        Some(JsonVal::Num(n)) => Some(*n),
        _ => None,
    }
}

fn is_null(map: &HashMap<String, JsonVal>, key: &str) -> bool {
    matches!(map.get(key), Some(JsonVal::Null))
}

// ---------- auth ----------

/// Token scope enforcement for the REST API. Password
/// authentication (scopes = None) and full-scope tokens pass. A
/// git-only token may not use the API at all; a read-only token
/// may only issue safe (GET/HEAD) requests. Legacy scope values
/// ("git", "") parse as Full in `futsunushi::token_scope`, so
/// tokens with those legacy values retain full access.
fn check_token_scope(scopes: Option<&str>, req: &Request) -> Result<(), Response> {
    let Some(sc) = scopes else { return Ok(()) };
    match futsunushi::token_scope(sc) {
        futsunushi::TokenScope::Full => Ok(()),
        futsunushi::TokenScope::GitOnly => Err(api_err(
            403,
            "this token is restricted to git transport",
        )),
        futsunushi::TokenScope::ReadOnly => {
            let m = req.method.to_ascii_uppercase();
            if m == "GET" || m == "HEAD" {
                Ok(())
            } else {
                Err(api_err(403, "this token is read-only"))
            }
        }
    }
}

pub(crate) fn api_user(state: &AppState, req: &Request) -> Result<User, Response> {
    let authz = req.headers.get("authorization");
    if let Some(token) = authz.and_then(|a| a.strip_prefix("Bearer ")) {
        // Bearer tokens are 256-bit random values checked with a cheap
        // hash lookup: guessing is infeasible and verification costs
        // no argon2 work, so no failure limiting is applied to this
        // path. Basic credentials ARE limited inside
        // git_http::authenticate (docs/security.md R-2).
        let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
        let (uid, scopes) = db::api_token_auth(&conn, &futsunushi::sha256_hex(token.trim()))
            .map_err(|_| api_err(500, "db error"))?
            .ok_or_else(|| api_err(401, "authentication required"))?;
        let user = db::user_by_id(&conn, uid)
            .map_err(|_| api_err(500, "db error"))?
            .ok_or_else(|| api_err(401, "authentication required"))?;
        // Disabled accounts lose API access too.
        if !db::user_is_active(&conn, user.id).unwrap_or(false) {
            return Err(api_err(401, "authentication required"));
        }
        check_token_scope(Some(&scopes), req)?;
        db::set_journal_actor(&conn, &user);
        return Ok(user);
    }
    match crate::git_http::authenticate(state, req) {
        crate::git_http::AuthOutcome::User(u, scopes) => {
            check_token_scope(scopes.as_deref(), req)?;
            Ok(u)
        }
        crate::git_http::AuthOutcome::Blocked => Err(api_err(
            429,
            "too many failed authentication attempts; try again later",
        )),
        crate::git_http::AuthOutcome::Rejected => {
            Err(api_err(401, "authentication required"))
        }
    }
}

/// Existence-hiding 404. The security
/// policy (docs/security.md section 2.2 / T-1) deliberately answers
/// non-members with 404 on every surface — web, API and git — so a
/// project's existence is not revealed to outsiders. Splitting the
/// API error into "no such project" vs "not a member" would break
/// that rule, so both cases keep returning ONE identical response.
/// What changed for diagnosability: the shared message now names
/// both causes (for the AI worker the usual one is a missing
/// membership), and `log_not_member` records the actual case in the
/// server log, where the operator can see it without the response
/// leaking anything to the caller.
fn not_found_or_not_member(kind: &str) -> Response {
    api_err(
        404,
        &format!("{kind} not found (or the caller is not a project member)"),
    )
}

fn log_not_member(user: &User, project: &db::Project) {
    // Structured key=value line: shared
    // with the web and git surfaces via access_log.rs, so one grep
    // finds every denial. The API response itself is unchanged.
    crate::access_log::log_not_member("api", user, project);
}

fn require_project_role(
    state: &AppState,
    req: &Request,
    project_key: &str,
    write: bool,
) -> Result<(User, db::Project, String), Response> {
    let user = api_user(state, req)?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let project = db::project_by_key(&conn, project_key)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("project"))?;
    let role = match db::member_role(&conn, project.id, &user)
        .map_err(|_| api_err(500, "db error"))?
    {
        Some(r) => r,
        None => {
            log_not_member(&user, &project);
            return Err(not_found_or_not_member("project"));
        }
    };
    if write && role != "admin" && role != "developer" {
        return Err(api_err(403, "write access denied"));
    }
    Ok((user, project, role))
}

/// Resolve an assignee given either `assignee_id` or `assignee_login`;
/// must be a project member. Ok(None) = unassigned.
fn resolve_assignee(
    conn: &db::Connection,
    project_id: i64,
    map: &HashMap<String, JsonVal>,
) -> Result<Option<i64>, Response> {
    let candidate = if is_null(map, "assignee_id") || is_null(map, "assignee_login") {
        None
    } else if let Some(id) = get_i64(map, "assignee_id") {
        Some(id)
    } else if let Some(login) = get_str(map, "assignee_login") {
        match db::user_by_login(conn, &login).map_err(|_| api_err(500, "db error"))? {
            Some(u) => Some(u.id),
            None => return Err(api_err(400, "assignee_login: user not found")),
        }
    } else {
        return Ok(None);
    };
    if let Some(uid) = candidate {
        let members = db::members_with_ids(conn, project_id).map_err(|_| api_err(500, "db error"))?;
        if !members.iter().any(|(id, ..)| *id == uid) {
            return Err(api_err(400, "assignee is not a project member"));
        }
    }
    Ok(candidate)
}

fn resolve_parent(
    conn: &db::Connection,
    project_id: i64,
    map: &HashMap<String, JsonVal>,
    self_id: Option<i64>,
) -> Result<Option<i64>, Response> {
    if is_null(map, "parent_issue_id") || is_null(map, "parent_number") {
        return Ok(None);
    }
    let parent = if let Some(id) = get_i64(map, "parent_issue_id") {
        db::issue_by_id(conn, id).map_err(|_| api_err(500, "db error"))?
    } else if let Some(num) = get_i64(map, "parent_number") {
        db::issue_by_number(conn, project_id, num).map_err(|_| api_err(500, "db error"))?
    } else {
        return Ok(None);
    };
    match parent {
        Some(p) if p.project_id == project_id && Some(p.id) != self_id => Ok(Some(p.id)),
        _ => Err(api_err(400, "parent issue not found in this project")),
    }
}

fn valid_date_api(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && s.chars().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

fn date_field(map: &HashMap<String, JsonVal>, key: &str) -> Result<Option<String>, Response> {
    if is_null(map, key) {
        return Ok(None);
    }
    match get_str(map, key) {
        Some(s) if valid_date_api(&s) => Ok(Some(s)),
        Some(_) => Err(api_err(400, &format!("{key}: expected YYYY-MM-DD"))),
        None => Ok(None),
    }
}

// ---------- endpoints ----------

pub async fn list_issues(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let (user, project, _role) = match require_project_role(&state, &req, &key, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Each filter parameter may be repeated (`?status_id=1&status_id=3`);
    // the values of one parameter are OR-ed, different parameters are
    // AND-ed. Values that are not numbers are ignored.
    let parse_filter = |name: &str| -> Vec<i64> {
        let mut out: Vec<i64> = Vec::new();
        for v in req.query_all(name) {
            if let Ok(id) = v.parse::<i64>() {
                if !out.contains(&id) {
                    out.push(id);
                }
            }
        }
        out
    };
    // `assignee=me` resolves to the caller — how the AI worker finds
    // the tickets assigned to it. Combined with `assignee_id` values,
    // the caller is added to the set (union).
    let mut assignee_ids = parse_filter("assignee_id");
    if req.query_all("assignee").contains(&"me") && !assignee_ids.contains(&user.id) {
        assignee_ids.push(user.id);
    }
    let filter = db::IssueFilter {
        status_ids: parse_filter("status_id"),
        tracker_ids: parse_filter("tracker_id"),
        assignee_ids,
        priorities: parse_filter("priority"),
    };
    let conn = state.db.lock().unwrap();
    let issues = match db::list_issues(&conn, project.id, &filter) {
        Ok(v) => v,
        Err(_) => return api_err(500, "db error"),
    };
    // `subject~`: partial (substring)
    // match on the subject, combinable with the id filters above.
    // Applied here rather than in db::IssueFilter, whose other
    // callers (web list / kanban / gantt) have their own filtering.
    let subject_query = req.query_get("subject~").map(|s| s.to_string());
    let issues: Vec<Issue> = issues
        .into_iter()
        .filter(|i| {
            subject_query
                .as_deref()
                .is_none_or(|q| q.is_empty() || i.subject.contains(q))
        })
        .collect();
    let items: Vec<String> = issues.iter().map(|i| issue_json(&conn, i, &key)).collect();
    api_json(200, format!("{{\"issues\":[{}]}}", items.join(",")))
}

pub async fn create_issue(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let (user, project, _role) = match require_project_role(&state, &req, &key, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let conn = state.db.lock().unwrap();
    // Issue template: `template_id` pre-fills the
    // fields the body omits — the global scope or this project's
    // own templates only.
    let template = match get_i64(&map, "template_id") {
        Some(tid) => match db::issue_template_by_id(&conn, tid) {
            Ok(Some(t)) if t.project_id.is_none() || t.project_id == Some(project.id) => {
                Some(t)
            }
            Ok(Some(_)) => {
                return api_err(400, "template_id belongs to another project")
            }
            Ok(None) => return api_err(400, "template_id not found"),
            Err(_) => return api_err(500, "db error"),
        },
        None => None,
    };
    let subject = match get_str(&map, "subject") {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => match &template {
            Some(t) if !t.subject.trim().is_empty() => t.subject.trim().to_string(),
            _ => return api_err(400, "subject is required"),
        },
    };
    let tracker_id = match get_i64(&map, "tracker_id") {
        Some(id) => {
            if db::tracker_by_id(&conn, id).ok().flatten().is_none() {
                return api_err(400, "tracker_id not found");
            }
            id
        }
        None => {
            if let Some(tid) = template.as_ref().and_then(|t| t.tracker_id) {
                tid
            } else {
                let trackers = db::list_trackers(&conn).unwrap_or_default();
                match trackers
                    .iter()
                    .find(|t| t.name == "タスク")
                    .or_else(|| trackers.first())
                {
                    Some(t) => t.id,
                    None => return api_err(500, "no trackers seeded"),
                }
            }
        }
    };
    // New issues always start in the default status, like the web
    // form. Accepting an arbitrary initial status_id here would let
    // API clients bypass the workflow's starting point
    // (docs/security.md R-6); later changes go through PATCH, which
    // validates transitions.
    let default_status_id = match db::default_status_id(&conn) {
        Ok(Some(id)) => id,
        _ => return api_err(500, "no statuses seeded"),
    };
    let status_id = match get_i64(&map, "status_id") {
        Some(id) => {
            if db::status_by_id(&conn, id).ok().flatten().is_none() {
                return api_err(400, "status_id not found");
            }
            if id != default_status_id {
                return api_err(
                    400,
                    "status_id: new issues must start in the default status",
                );
            }
            id
        }
        None => default_status_id,
    };
    let assignee_id = match resolve_assignee(&conn, project.id, &map) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // The template's assignee applies only when the body does not
    // mention the assignee at all (an explicit null stays an
    // explicit "unassigned"), and only for project members.
    let assignee_id = if assignee_id.is_none()
        && !map.contains_key("assignee_id")
        && !map.contains_key("assignee_login")
    {
        match template.as_ref().and_then(|t| t.assignee_id) {
            Some(uid) => {
                let members =
                    db::members_with_ids(&conn, project.id).unwrap_or_default();
                if members.iter().any(|(id, ..)| *id == uid) {
                    Some(uid)
                } else {
                    None
                }
            }
            None => None,
        }
    } else {
        assignee_id
    };
    let parent_issue_id = match resolve_parent(&conn, project.id, &map, None) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let priority = get_i64(&map, "priority")
        .or_else(|| template.as_ref().and_then(|t| t.priority))
        .unwrap_or(2);
    if !(1..=4).contains(&priority) {
        return api_err(400, "priority must be 1..4");
    }
    let done_ratio = get_i64(&map, "done_ratio").unwrap_or(0);
    if !(0..=100).contains(&done_ratio) {
        return api_err(400, "done_ratio must be 0..100");
    }
    let start_date = match date_field(&map, "start_date") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let due_date = match date_field(&map, "due_date") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let new = db::NewIssue {
        project_id: project.id,
        tracker_id,
        status_id,
        subject,
        description: get_str(&map, "description")
            .or_else(|| template.as_ref().map(|t| t.description.clone()))
            .unwrap_or_default(),
        author_id: user.id,
        assignee_id,
        priority,
        start_date,
        due_date,
        estimated_hours: get_f64(&map, "estimated_hours"),
        done_ratio,
        parent_issue_id,
    };
    match db::create_issue(&conn, &new) {
        Ok(id) => {
            let _ = db::add_journal(&conn, id, user.id, None, "チケットを作成");
            crate::sarutahiko::emit(crate::sarutahiko::Event::issue(
                "issue.created",
                project.id,
                user.id,
                id,
            ));
            crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::issue(
                "issue.created",
                project.id,
                user.id,
                id,
            ));
            match db::issue_by_id(&conn, id) {
                Ok(Some(issue)) => {
                    // Notifications: same events as the
                    // web create form.
                    crate::kotoshironushi::issue_created(&state, &conn, &issue, &user);
                    api_json(201, issue_json(&conn, &issue, &key))
                }
                _ => api_err(500, "db error"),
            }
        }
        Err(_) => api_err(500, "db error"),
    }
}

fn load_issue_for_user(
    state: &AppState,
    req: &Request,
    write: bool,
) -> Result<(User, db::Project, Issue), Response> {
    let user = api_user(state, req)?;
    let id: i64 = req
        .param("id")
        .unwrap_or("")
        .parse()
        .map_err(|_| api_err(404, "issue not found"))?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let issue = db::issue_by_id(&conn, id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("issue"))?;
    let project = db::project_by_id(&conn, issue.project_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("issue"))?;
    let role = match db::member_role(&conn, project.id, &user)
        .map_err(|_| api_err(500, "db error"))?
    {
        Some(r) => r,
        None => {
            log_not_member(&user, &project);
            return Err(not_found_or_not_member("issue"));
        }
    };
    if write && role != "admin" && role != "developer" {
        return Err(api_err(403, "write access denied"));
    }
    Ok((user, project, issue))
}

/// The single-issue response shared by GET /api/v1/issues/:id and
/// GET /api/v1/projects/:key/issues/:number: the issue
/// fields plus its journals and linked commits.
fn issue_detail_json(conn: &db::Connection, project: &db::Project, issue: &Issue) -> String {
    let mut body = issue_json(conn, issue, &project.key);
    body.pop(); // drop trailing '}' to append journals/commits
    let journals = db::list_journals(&conn, issue.id).unwrap_or_default();
    let mut jitems = Vec::new();
    for j in &journals {
        let login = db::user_by_id(&conn, j.user_id)
            .ok()
            .flatten()
            .map(|u| u.login)
            .unwrap_or_default();
        jitems.push(format!(
            "{{\"id\":{},\"user\":{},\"comment\":{},\"details\":{},\"created_at\":{}{}}}",
            j.id,
            jstr(&login),
            jopt_str(&j.comment),
            jstr(&j.details),
            j.created_at,
            crate::web::iso_field("created_at", j.created_at)
        ));
    }
    let links = db::issue_commit_links(&conn, issue.id).unwrap_or_default();
    let citems: Vec<String> = links
        .iter()
        .map(|(_project_key, repo, hash)| {
            format!(
                "{{\"repository\":{},\"commit\":{}}}",
                jstr(repo),
                jstr(hash)
            )
        })
        .collect();
    body.push_str(&format!(
        ",\"journals\":[{}],\"commits\":[{}]}}",
        jitems.join(","),
        citems.join(",")
    ));
    body
}

pub async fn get_issue(state: AppState, req: Request) -> Response {
    let (_user, project, issue) = match load_issue_for_user(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    api_json(200, issue_detail_json(&conn, &project, &issue))
}

/// GET /api/v1/issues/:id/transitions:
/// the statuses this issue may move to from its current status,
/// under its tracker's workflow — the same list the PATCH error
/// message names when a transition is rejected.
pub async fn issue_transitions(state: AppState, req: Request) -> Response {
    let (_user, _project, issue) = match load_issue_for_user(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    let current = db::status_by_id(&conn, issue.status_id).ok().flatten();
    let allowed = db::allowed_next_statuses(&conn, issue.tracker_id, issue.status_id)
        .unwrap_or_default();
    let items: Vec<String> = allowed
        .iter()
        .map(|s| {
            format!(
                "{{\"id\":{},\"name\":{},\"is_closed\":{}}}",
                s.id,
                jstr(&s.name),
                s.is_closed
            )
        })
        .collect();
    api_json(
        200,
        format!(
            "{{\"issue_id\":{},\"status_id\":{},\"status\":{},\"transitions\":[{}]}}",
            issue.id,
            issue.status_id,
            jopt_str(&current.map(|s| s.name)),
            items.join(",")
        ),
    )
}

/// GET /api/v1/projects/:key/issues/:number:
/// fetch an issue by the per-project number the
/// web UI shows, instead of the database-wide id used by
/// /api/v1/issues/:id (kept for compatibility). Same response
/// shape as the by-id endpoint.
pub async fn get_issue_by_number(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let (_user, project, _role) = match require_project_role(&state, &req, &key, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let number: i64 = match req.param("number").unwrap_or("").parse() {
        Ok(n) => n,
        Err(_) => return not_found_or_not_member("issue"),
    };
    let conn = state.db.lock().unwrap();
    let issue = match db::issue_by_number(&conn, project.id, number) {
        Ok(Some(i)) => i,
        Ok(None) => return not_found_or_not_member("issue"),
        Err(_) => return api_err(500, "db error"),
    };
    api_json(200, issue_detail_json(&conn, &project, &issue))
}

// ---------- global master lists ----------
//
// Statuses and trackers are instance-wide master data (the web UI's
// workflow settings edit the same tables), so these two endpoints
// only require an authenticated API user — no project membership.

pub async fn list_statuses(state: AppState, req: Request) -> Response {
    if let Err(r) = api_user(&state, &req) {
        return r;
    }
    let conn = state.db.lock().unwrap();
    let statuses = match db::list_statuses(&conn) {
        Ok(v) => v,
        Err(_) => return api_err(500, "db error"),
    };
    let items: Vec<String> = statuses
        .iter()
        .map(|s| {
            format!(
                "{{\"id\":{},\"name\":{},\"is_closed\":{},\"position\":{}}}",
                s.id,
                jstr(&s.name),
                s.is_closed,
                s.position
            )
        })
        .collect();
    api_json(200, format!("{{\"statuses\":[{}]}}", items.join(",")))
}

pub async fn list_trackers(state: AppState, req: Request) -> Response {
    if let Err(r) = api_user(&state, &req) {
        return r;
    }
    let conn = state.db.lock().unwrap();
    let trackers = match db::list_trackers(&conn) {
        Ok(v) => v,
        Err(_) => return api_err(500, "db error"),
    };
    let items: Vec<String> = trackers
        .iter()
        .map(|t| {
            format!(
                "{{\"id\":{},\"name\":{},\"position\":{}}}",
                t.id,
                jstr(&t.name),
                t.position
            )
        })
        .collect();
    api_json(200, format!("{{\"trackers\":[{}]}}", items.join(",")))
}

pub async fn patch_issue(state: AppState, req: Request) -> Response {
    let (user, project, issue) = match load_issue_for_user(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let conn = state.db.lock().unwrap();
    let mut updated = issue.clone();
    let mut changes: Vec<String> = Vec::new();
    let status_name = |id: i64| {
        db::status_by_id(&conn, id)
            .ok()
            .flatten()
            .map(|s| s.name)
            .unwrap_or_default()
    };
    let login_of = |id: Option<i64>| -> String {
        id.and_then(|uid| db::user_by_id(&conn, uid).ok().flatten().map(|u| u.login))
            .unwrap_or_else(|| "－".to_string())
    };

    if let Some(s) = get_str(&map, "subject") {
        if s.trim().is_empty() {
            return api_err(400, "subject must not be empty");
        }
        if s.trim() != issue.subject {
            changes.push(format!("題名: {} → {}", issue.subject, s.trim()));
            updated.subject = s.trim().to_string();
        }
    }
    if let Some(d) = get_str(&map, "description") {
        if d != issue.description {
            changes.push("説明を更新".to_string());
            updated.description = d;
        }
    }
    if let Some(tid) = get_i64(&map, "tracker_id") {
        if db::tracker_by_id(&conn, tid).ok().flatten().is_none() {
            return api_err(400, "tracker_id not found");
        }
        updated.tracker_id = tid;
    }
    // The target status may be given by id or by name (`status_name`,
    // e.g. "レビュー中") — the name form spares API clients (the AI
    // worker) from having to know the seeded ids.
    let status_target = match get_i64(&map, "status_id") {
        Some(id) => Some(id),
        None => match get_str(&map, "status_name") {
            Some(name) => match db::status_by_name(&conn, &name).ok().flatten() {
                Some(s) => Some(s.id),
                None => return api_err(400, "status_name not found"),
            },
            None => None,
        },
    };
    if let Some(sid) = status_target {
        if db::status_by_id(&conn, sid).ok().flatten().is_none() {
            return api_err(400, "status_id not found");
        }
        if sid != issue.status_id {
            let ok = db::can_transition(&conn, updated.tracker_id, issue.status_id, sid)
                .unwrap_or(false);
            if !ok {
                // Name the transitions the workflow DOES allow from
                // the current status, so the caller can pick a valid
                // target without a separate lookup (the
                // GET /api/v1/issues/:id/transitions returns the
                // same list).
                let allowed = db::allowed_next_statuses(&conn, updated.tracker_id, issue.status_id)
                    .unwrap_or_default();
                let names = if allowed.is_empty() {
                    "none".to_string()
                } else {
                    allowed
                        .iter()
                        .map(|s| s.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return api_err(
                    400,
                    &format!(
                        "status transition not allowed by workflow: {} -> {} (allowed transitions from {}: {})",
                        status_name(issue.status_id),
                        status_name(sid),
                        status_name(issue.status_id),
                        names
                    ),
                );
            }
            changes.push(format!(
                "ステータス: {} → {}",
                status_name(issue.status_id),
                status_name(sid)
            ));
            updated.status_id = sid;
        }
    }
    if map.contains_key("assignee_id") || map.contains_key("assignee_login") {
        match resolve_assignee(&conn, project.id, &map) {
            Ok(v) => {
                if v != issue.assignee_id {
                    changes.push(format!(
                        "担当者: {} → {}",
                        login_of(issue.assignee_id),
                        login_of(v)
                    ));
                    updated.assignee_id = v;
                }
            }
            Err(r) => return r,
        }
    }
    if let Some(p) = get_i64(&map, "priority") {
        if !(1..=4).contains(&p) {
            return api_err(400, "priority must be 1..4");
        }
        if p != issue.priority {
            changes.push(format!(
                "優先度: {} → {}",
                db::priority_label(issue.priority),
                db::priority_label(p)
            ));
            updated.priority = p;
        }
    }
    if map.contains_key("start_date") {
        match date_field(&map, "start_date") {
            Ok(v) => {
                if v != issue.start_date {
                    changes.push("開始日を更新".to_string());
                    updated.start_date = v;
                }
            }
            Err(r) => return r,
        }
    }
    if map.contains_key("due_date") {
        match date_field(&map, "due_date") {
            Ok(v) => {
                if v != issue.due_date {
                    changes.push("期日を更新".to_string());
                    updated.due_date = v;
                }
            }
            Err(r) => return r,
        }
    }
    if map.contains_key("estimated_hours") {
        let v = if is_null(&map, "estimated_hours") {
            None
        } else {
            get_f64(&map, "estimated_hours")
        };
        if v != issue.estimated_hours {
            changes.push("予定工数を更新".to_string());
            updated.estimated_hours = v;
        }
    }
    if let Some(r) = get_i64(&map, "done_ratio") {
        if !(0..=100).contains(&r) {
            return api_err(400, "done_ratio must be 0..100");
        }
        if r != issue.done_ratio {
            changes.push(format!("進捗率: {}% → {}%", issue.done_ratio, r));
            updated.done_ratio = r;
        }
    }
    if map.contains_key("parent_issue_id") || map.contains_key("parent_number") {
        match resolve_parent(&conn, project.id, &map, Some(issue.id)) {
            Ok(v) => {
                if v != issue.parent_issue_id {
                    changes.push("親チケットを更新".to_string());
                    updated.parent_issue_id = v;
                }
            }
            Err(r) => return r,
        }
    }

    if !changes.is_empty() {
        if db::update_issue(&conn, &updated).is_err() {
            return api_err(500, "db error");
        }
        let changes_text = changes.join("\n");
        let _ = db::add_journal(&conn, issue.id, user.id, None, &changes_text);
        // Notifications: assignment / status change.
        crate::kotoshironushi::issue_changed(&state, &conn, &issue, &updated, &user);
        crate::sarutahiko::emit(
            crate::sarutahiko::Event::issue(
                "issue.updated",
                project.id,
                user.id,
                issue.id,
            )
            .with_changes(changes_text),
        );
        crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::issue(
            "issue.updated",
            project.id,
            user.id,
            issue.id,
        ));
    }
    match db::issue_by_id(&conn, issue.id) {
        Ok(Some(fresh)) => api_json(200, issue_json(&conn, &fresh, &project.key)),
        _ => api_err(500, "db error"),
    }
}

// ---------- time entries ----------
//
// The endpoint the AI worker will use to log its own work time.

fn time_entry_json(conn: &db::Connection, e: &db::TimeEntry) -> String {
    let login = db::user_by_id(conn, e.user_id)
        .ok()
        .flatten()
        .map(|u| u.login)
        .unwrap_or_default();
    format!(
        "{{\"id\":{},\"issue_id\":{},\"user\":{},\"user_id\":{},\"spent_on\":{},\
         \"hours\":{},\"activity\":{},\"comment\":{},\"created_at\":{}{}}}",
        e.id,
        e.issue_id,
        jstr(&login),
        e.user_id,
        jstr(&e.spent_on),
        e.hours,
        jstr(&e.activity),
        jstr(&e.comment),
        e.created_at,
        crate::web::iso_field("created_at", e.created_at)
    )
}

/// Hours must be positive and in 0.25 steps (Redmine-style logging).
fn valid_hours(h: f64) -> bool {
    h > 0.0 && h <= 999.0 && ((h * 4.0) - (h * 4.0).round()).abs() < 1e-9
}

pub async fn list_time_entries(state: AppState, req: Request) -> Response {
    let (_user, _project, issue) = match load_issue_for_user(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    let entries = match db::list_time_entries(&conn, issue.id) {
        Ok(v) => v,
        Err(_) => return api_err(500, "db error"),
    };
    let items: Vec<String> = entries.iter().map(|e| time_entry_json(&conn, e)).collect();
    let total = db::spent_hours_for_issue(&conn, issue.id).unwrap_or(0.0);
    api_json(
        200,
        format!(
            "{{\"time_entries\":[{}],\"total_hours\":{}}}",
            items.join(","),
            total
        ),
    )
}

pub async fn create_time_entry(state: AppState, req: Request) -> Response {
    let (user, _project, issue) = match load_issue_for_user(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let spent_on = match get_str(&map, "spent_on") {
        Some(s) if valid_date_api(&s) => s,
        Some(_) => return api_err(400, "spent_on: expected YYYY-MM-DD"),
        None => return api_err(400, "spent_on is required"),
    };
    let hours = match get_f64(&map, "hours") {
        Some(h) if valid_hours(h) => h,
        _ => return api_err(400, "hours must be a positive multiple of 0.25"),
    };
    let activity = get_str(&map, "activity").unwrap_or_else(|| "開発".to_string());
    let comment = get_str(&map, "comment").unwrap_or_default();
    let conn = state.db.lock().unwrap();
    // Activity validation: the seeded
    // defaults plus the activity names already present in this
    // project's time entries — migrated projects keep their source
    // category names (設計作業 / 開発作業 …), which a fixed list
    // would reject. Arbitrary new names are still refused, and the
    // error lists what this project accepts.
    match db::valid_time_activity(&conn, issue.project_id, &activity) {
        Ok(true) => {}
        Ok(false) => {
            let allowed = db::project_time_activities(&conn, issue.project_id)
                .unwrap_or_default()
                .join("/");
            return api_err(
                400,
                &format!("activity must be one of {allowed}"),
            );
        }
        Err(_) => return api_err(500, "db error"),
    }
    match db::create_time_entry(&conn, issue.id, user.id, &spent_on, hours, &activity, &comment) {
        Ok(id) => {
            crate::sarutahiko::emit(crate::sarutahiko::Event::time_entry(
                issue.project_id,
                user.id,
                issue.id,
                id,
            ));
            match db::time_entry_by_id(&conn, id) {
                Ok(Some(e)) => api_json(201, time_entry_json(&conn, &e)),
                _ => api_err(500, "db error"),
            }
        }
        Err(_) => api_err(500, "db error"),
    }
}

/// Load a time entry (route param `id`) together with its project
/// and the caller's role, following the same existence-hiding rule
/// as the other loaders: an unknown id, a missing issue or project,
/// and a caller who is not a project member all answer with the
/// same 404. Only the entry owner or a project admin may change an
/// entry, mirroring the web UI's rule for editing entries.
fn load_time_entry_for_user(
    state: &AppState,
    req: &Request,
) -> Result<(User, db::Project, String, db::TimeEntry), Response> {
    let user = api_user(state, req)?;
    let id: i64 = match req.param("id").unwrap_or("").parse() {
        Ok(v) => v,
        Err(_) => return Err(not_found_or_not_member("time entry")),
    };
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let entry = db::time_entry_by_id(&conn, id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("time entry"))?;
    let issue = db::issue_by_id(&conn, entry.issue_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("time entry"))?;
    let project = db::project_by_id(&conn, issue.project_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("time entry"))?;
    let role = match db::member_role(&conn, project.id, &user)
        .map_err(|_| api_err(500, "db error"))?
    {
        Some(r) => r,
        None => {
            log_not_member(&user, &project);
            return Err(not_found_or_not_member("time entry"));
        }
    };
    if entry.user_id != user.id && role != "admin" {
        return Err(api_err(
            403,
            "only the entry owner or a project admin can change time entries",
        ));
    }
    Ok((user, project, role, entry))
}

pub async fn delete_time_entry(state: AppState, req: Request) -> Response {
    let (_user, _project, _role, entry) = match load_time_entry_for_user(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    let body = time_entry_json(&conn, &entry);
    match db::delete_time_entry(&conn, entry.id) {
        Ok(()) => api_json(200, body),
        Err(_) => api_err(500, "db error"),
    }
}

pub async fn patch_time_entry(state: AppState, req: Request) -> Response {
    let (_user, project, _role, entry) = match load_time_entry_for_user(&state, &req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let conn = state.db.lock().unwrap();
    let mut updated = entry.clone();
    // Only hours, activity and comment may change here; any other
    // key in the body (spent_on included) is ignored.
    if map.contains_key("hours") {
        match get_f64(&map, "hours") {
            Some(h) if valid_hours(h) => updated.hours = h,
            _ => return api_err(400, "hours must be a positive multiple of 0.25"),
        }
    }
    if map.contains_key("activity") {
        let activity = match get_str(&map, "activity") {
            Some(a) => a,
            None => {
                let allowed = db::project_time_activities(&conn, project.id)
                    .unwrap_or_default()
                    .join("/");
                return api_err(400, &format!("activity must be one of {allowed}"));
            }
        };
        match db::valid_time_activity(&conn, project.id, &activity) {
            Ok(true) => updated.activity = activity,
            Ok(false) => {
                let allowed = db::project_time_activities(&conn, project.id)
                    .unwrap_or_default()
                    .join("/");
                return api_err(400, &format!("activity must be one of {allowed}"));
            }
            Err(_) => return api_err(500, "db error"),
        }
    }
    if map.contains_key("comment") {
        if let Some(c) = get_str(&map, "comment") {
            updated.comment = c;
        } else if is_null(&map, "comment") {
            updated.comment = String::new();
        }
    }
    if db::update_time_entry(&conn, &updated).is_err() {
        return api_err(500, "db error");
    }
    match db::time_entry_by_id(&conn, entry.id) {
        Ok(Some(fresh)) => api_json(200, time_entry_json(&conn, &fresh)),
        Ok(None) => api_json(200, time_entry_json(&conn, &updated)),
        Err(_) => api_err(500, "db error"),
    }
}

// ---------- issue comments & project repositories ----------
//
// Small additions the AI worker's loop needs: post a progress comment
// on an issue, and resolve a project's repositories (name -> id) so it
// can call the pulls API below.

fn journal_json(conn: &db::Connection, j: &db::Journal, deleted: bool) -> String {
    let login = db::user_by_id(conn, j.user_id)
        .ok()
        .flatten()
        .map(|u| u.login)
        .unwrap_or_default();
    // The comment is rendered from the journal row as passed in:
    // callers reload the row after a mutation, so an edit shows the
    // new body and a tombstone (comment cleared to NULL) shows null.
    // `deleted` only carries the tombstone flag.
    let comment = jopt_str(&j.comment);
    format!(
        "{{\"id\":{},\"issue_id\":{},\"user\":{},\"user_id\":{},\"comment\":{},\"details\":{},\
         \"created_at\":{}{},\"deleted\":{}}}",
        j.id,
        j.issue_id,
        jstr(&login),
        j.user_id,
        comment,
        jstr(&j.details),
        j.created_at,
        crate::web::iso_field("created_at", j.created_at),
        deleted
    )
}

/// Load an issue comment (route params `id` = issue id and
/// `comment_id` = journal id) together with its issue and project,
/// following the same existence-hiding rule as the other loaders:
/// an unknown id, a missing issue or project, a journal that does
/// not belong to the issue, and a caller who is not a project member
/// all answer with the same 404. Only the comment author or a
/// project admin may manage a comment; `member_role` returns
/// "admin" for site administrators, so they pass automatically.
/// `action` is the verb used in the 403 message ("delete" or
/// "edit"), so each endpoint words its own refusal.
fn load_issue_comment_for_user(
    state: &AppState,
    req: &Request,
    action: &str,
) -> Result<(User, db::Project, Issue, db::Journal), Response> {
    let user = api_user(state, req)?;
    let id: i64 = match req.param("id").unwrap_or("").parse() {
        Ok(v) => v,
        Err(_) => return Err(not_found_or_not_member("comment")),
    };
    let comment_id: i64 = match req.param("comment_id").unwrap_or("").parse() {
        Ok(v) => v,
        Err(_) => return Err(not_found_or_not_member("comment")),
    };
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let issue = db::issue_by_id(&conn, id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("comment"))?;
    let project = db::project_by_id(&conn, issue.project_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("comment"))?;
    let journal = db::journal_by_id(&conn, comment_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("comment"))?;
    if journal.issue_id != issue.id {
        return Err(not_found_or_not_member("comment"));
    }
    let role = match db::member_role(&conn, project.id, &user)
        .map_err(|_| api_err(500, "db error"))?
    {
        Some(r) => r,
        None => {
            log_not_member(&user, &project);
            return Err(not_found_or_not_member("comment"));
        }
    };
    if journal.user_id != user.id && role != "admin" {
        return Err(api_err(
            403,
            &format!(
                "only the comment author or a project admin can {action} comments"
            ),
        ));
    }
    Ok((user, project, issue, journal))
}

/// The details line recorded when a note is tombstoned, rendered in
/// the acting user's locale: who deleted the note, whose note it
/// was, and when (ISO 8601 UTC, the API's timestamp style).
fn note_deleted_record(conn: &db::Connection, actor: &User, journal: &db::Journal) -> String {
    let author = db::user_by_id(conn, journal.user_id)
        .ok()
        .flatten()
        .map(|u| u.login)
        .unwrap_or_default();
    crate::i18n::tf(
        &actor.locale,
        "issue.note.deleted_record",
        &[
            ("deleter", &actor.login),
            ("author", &author),
            ("at", &crate::web::fmt_iso(db::now_unix())),
        ],
    )
}

pub async fn delete_issue_comment(state: AppState, req: Request) -> Response {
    let (user, _project, _issue, journal) =
        match load_issue_comment_for_user(&state, &req, "delete") {
            Ok(v) => v,
            Err(r) => return r,
        };
    let conn = state.db.lock().unwrap();
    let record = note_deleted_record(&conn, &user, &journal);
    match db::delete_journal_note(&conn, &journal, &record) {
        // Already a tombstone: there is no note left to delete.
        Ok(false) => api_err(400, "comment already deleted"),
        Ok(true) => match db::journal_by_id(&conn, journal.id) {
            Ok(Some(fresh)) => api_json(200, journal_json(&conn, &fresh, true)),
            _ => api_err(500, "db error"),
        },
        Err(_) => api_err(500, "db error"),
    }
}

pub async fn update_issue_comment(state: AppState, req: Request) -> Response {
    let (_user, _project, _issue, journal) =
        match load_issue_comment_for_user(&state, &req, "edit") {
            Ok(v) => v,
            Err(r) => return r,
        };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let text = get_str(&map, "body").or_else(|| get_str(&map, "comment"));
    let text = match text {
        Some(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => return api_err(400, "body is required"),
    };
    // A tombstone has no note left to edit.
    let has_note = journal
        .comment
        .as_deref()
        .map(|c| !c.trim().is_empty())
        .unwrap_or(false);
    if !has_note {
        return api_err(400, "comment already deleted");
    }
    let conn = state.db.lock().unwrap();
    if db::update_journal_note(&conn, journal.id, &text).is_err() {
        return api_err(500, "db error");
    }
    match db::journal_by_id(&conn, journal.id) {
        Ok(Some(fresh)) => api_json(200, journal_json(&conn, &fresh, false)),
        _ => api_err(500, "db error"),
    }
}

pub async fn create_issue_comment(state: AppState, req: Request) -> Response {
    let (user, _project, issue) = match load_issue_for_user(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let text = get_str(&map, "body").or_else(|| get_str(&map, "comment"));
    let text = match text {
        Some(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => return api_err(400, "body is required"),
    };
    // Quick actions: the same line-command
    // interpretation as the web comment form, so the AI worker's
    // progress comments can drive the issue (assign/due/spend/
    // close/reopen) instead of only narrating it. A body made
    // only of commands is valid when at least one executed; the
    // response keeps its shape, with the remaining text (commands
    // removed) as the comment.
    let conn = state.db.lock().unwrap();
    // The /spend quick action's default work date is "today" for
    // the calling account: its own time zone
    // setting when it has one, else the effective site default
    // (site setting, then the environment value). The API's
    // timestamp fields themselves stay UTC (see *_at_iso).
    let today = {
        let tz = db::user_timezone(&conn, user.id)
            .ok()
            .flatten()
            .and_then(|spec| crate::tz::parse(&spec))
            .unwrap_or_else(|| {
                crate::tz::effective_site_default(&conn, &state.config.site_timezone)
            });
        tz.date_string(db::now_unix())
    };
    let outcome = crate::issues_web::apply_comment_with_quick_actions(
        &conn, &issue, user.id, &text, &today,
    );
    if outcome.duplicate {
        return api_err(409, "duplicate comment");
    }
    if outcome.journal_id == 0 {
        return api_err(400, "body is required");
    }
    if outcome.changed {
        crate::sarutahiko::emit(
            crate::sarutahiko::Event::issue(
                "issue.updated",
                issue.project_id,
                user.id,
                issue.id,
            )
            .with_changes(outcome.changes_text.clone()),
        );
        crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::issue(
            "issue.updated",
            issue.project_id,
            user.id,
            issue.id,
        ));
    }
    if let Some(entry_id) = outcome.spent_entry {
        crate::sarutahiko::emit(crate::sarutahiko::Event::time_entry(
            issue.project_id,
            user.id,
            issue.id,
            entry_id,
        ));
    }
    if !outcome.remaining.is_empty() {
        crate::sarutahiko::emit(
            crate::sarutahiko::Event::issue(
                "issue.commented",
                issue.project_id,
                user.id,
                issue.id,
            )
            .with_comment(outcome.remaining.clone()),
        );
        // Notifications: mentions in the comment.
        crate::kotoshironushi::mentions_issue(&state, &conn, &issue, &user, &outcome.remaining);
    }
    if outcome.changed {
        // Quick actions may have moved the assignee or the status.
        if let Some(after) = db::issue_by_id(&conn, issue.id).ok().flatten() {
            crate::kotoshironushi::issue_changed(&state, &conn, &issue, &after, &user);
        }
    }
    let created = db::now_unix();
    api_json(
        201,
        format!(
            "{{\"id\":{},\"issue_id\":{},\"user\":{},\"comment\":{},\"created_at\":{}{}}}",
            outcome.journal_id,
            issue.id,
            jstr(&user.login),
            jstr(&outcome.remaining),
            created,
            crate::web::iso_field("created_at", created)
        ),
    )
}

pub async fn list_project_repos(state: AppState, req: Request) -> Response {
    let key = req.param("key").unwrap_or("").to_string();
    let (_user, project, _role) = match require_project_role(&state, &req, &key, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    let repos = match db::repos_for_project(&conn, project.id) {
        Ok(v) => v,
        Err(_) => return api_err(500, "db error"),
    };
    let items: Vec<String> = repos
        .iter()
        .map(|r| {
            format!(
                "{{\"id\":{},\"name\":{},\"default_branch\":{},\"project_key\":{}}}",
                r.id,
                jstr(&r.name),
                jstr(&r.default_branch),
                jstr(&key)
            )
        })
        .collect();
    api_json(200, format!("{{\"repositories\":[{}]}}", items.join(",")))
}

// ---------- pull requests ----------
//
// The API counterpart of pulls_web.rs: same validations and the same
// merge implementation (pulls_web::perform_merge_for). AI accounts
// may merge by default; when a project disables AI merging
// (projects.ai_merge_allowed), an AI account's token gets a 403 here,
// mirroring the web UI (DESIGN.md 5.7).

use crate::db::{PullRequest, Repository};
use crate::git_ops;
use crate::pulls_web::{perform_merge_for, MergeFail};

fn pr_json(conn: &db::Connection, pr: &PullRequest, project_key: &str) -> String {
    let login_of = |id: Option<i64>| -> Option<String> {
        id.and_then(|uid| db::user_by_id(conn, uid).ok().flatten().map(|u| u.login))
    };
    let issue_numbers: Vec<String> = db::issues_for_pr(conn, pr.id)
        .unwrap_or_default()
        .iter()
        .map(|i| i.number.to_string())
        .collect();
    let reviewers: Vec<String> = db::list_pr_reviewers(conn, pr.id)
        .unwrap_or_default()
        .iter()
        .filter_map(|uid| login_of(Some(*uid)))
        .map(|l| jstr(&l))
        .collect();
    // Cross-repository PRs name their head repository; same-repo
    // PRs report nulls (additive fields, existing clients are
    // unaffected).
    let head_json = match db::pr_head_repo(conn, pr.id) {
        Ok(Some(h)) => {
            let key = db::project_by_id(conn, h.project_id)
                .ok()
                .flatten()
                .map(|p| p.key)
                .unwrap_or_default();
            format!(
                ",\"head_repository_id\":{},\"head_project_key\":{},\"head_repository\":{}",
                h.id,
                jstr(&key),
                jstr(&h.name)
            )
        }
        _ => ",\"head_repository_id\":null,\"head_project_key\":null,\"head_repository\":null"
            .to_string(),
    };
    format!(
        "{{\"id\":{},\"number\":{},\"repository_id\":{},\"project_key\":{},\
         \"source_branch\":{},\"target_branch\":{},\"title\":{},\"body\":{},\
         \"status\":{},\"draft\":{},\"author_id\":{},\"author\":{},\"merged_by\":{},\
         \"merged_at\":{},\"merge_method\":{},\"comment_count\":{},\
         \"issue_numbers\":[{}],\"reviewers\":[{}],\"created_at\":{},\"updated_at\":{}{}{}{}{}}}",
        pr.id,
        pr.number,
        pr.repository_id,
        jstr(project_key),
        jstr(&pr.source_branch),
        jstr(&pr.target_branch),
        jstr(&pr.title),
        jstr(&pr.body),
        jstr(&pr.status),
        db::pr_is_draft(conn, pr.id).unwrap_or(false),
        pr.author_id,
        jopt_str(&login_of(Some(pr.author_id))),
        jopt_str(&login_of(pr.merged_by)),
        jopt_i64(&pr.merged_at),
        jopt_str(&pr.merge_method),
        db::pr_comment_count(conn, pr.id).unwrap_or(0),
        issue_numbers.join(","),
        reviewers.join(","),
        pr.created_at,
        pr.updated_at,
        crate::web::iso_field("created_at", pr.created_at),
        crate::web::iso_field("updated_at", pr.updated_at),
        crate::web::iso_field("merged_at", pr.merged_at.unwrap_or(0)),
        head_json
    )
}

fn pr_comment_json(conn: &db::Connection, c: &db::PrComment) -> String {
    let login = db::user_by_id(conn, c.user_id)
        .ok()
        .flatten()
        .map(|u| u.login)
        .unwrap_or_default();
    format!(
        "{{\"id\":{},\"pr_id\":{},\"user\":{},\"user_id\":{},\"path\":{},\"line\":{},\
         \"kind\":{},\"body\":{},\"created_at\":{}{}}}",
        c.id,
        c.pr_id,
        jstr(&login),
        c.user_id,
        jopt_str(&c.path),
        jopt_i64(&c.line),
        jstr(&c.kind),
        jstr(&c.body),
        c.created_at,
        crate::web::iso_field("created_at", c.created_at)
    )
}

/// Load repo (route param `id`) + project and check the caller's role.
fn load_repo_for_api(
    state: &AppState,
    req: &Request,
    write: bool,
) -> Result<(User, db::Project, Repository), Response> {
    let user = api_user(state, req)?;
    let repo_id: i64 = req
        .param("id")
        .unwrap_or("")
        .parse()
        .map_err(|_| api_err(404, "repository not found"))?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let repo = db::repo_by_id(&conn, repo_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("repository"))?;
    let project = db::project_by_id(&conn, repo.project_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("repository"))?;
    let role = match db::member_role(&conn, project.id, &user)
        .map_err(|_| api_err(500, "db error"))?
    {
        Some(r) => r,
        None => {
            log_not_member(&user, &project);
            return Err(not_found_or_not_member("repository"));
        }
    };
    if write && role != "admin" && role != "developer" {
        return Err(api_err(403, "write access denied"));
    }
    Ok((user, project, repo))
}

/// Load PR (route param `id`) + repo + project and check the role.
fn load_pr_for_api(
    state: &AppState,
    req: &Request,
    write: bool,
) -> Result<(User, db::Project, Repository, PullRequest), Response> {
    let user = api_user(state, req)?;
    let pr_id: i64 = req
        .param("id")
        .unwrap_or("")
        .parse()
        .map_err(|_| api_err(404, "pull request not found"))?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let pr = db::pr_by_id(&conn, pr_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("pull request"))?;
    let repo = db::repo_by_id(&conn, pr.repository_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("pull request"))?;
    let project = db::project_by_id(&conn, repo.project_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| not_found_or_not_member("pull request"))?;
    let role = match db::member_role(&conn, project.id, &user)
        .map_err(|_| api_err(500, "db error"))?
    {
        Some(r) => r,
        None => {
            log_not_member(&user, &project);
            return Err(not_found_or_not_member("pull request"));
        }
    };
    if write && role != "admin" && role != "developer" {
        return Err(api_err(403, "write access denied"));
    }
    Ok((user, project, repo, pr))
}

pub async fn list_pulls(state: AppState, req: Request) -> Response {
    let (_user, project, repo) = match load_repo_for_api(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let status = req.query_get("status").map(|s| s.to_string());
    let conn = state.db.lock().unwrap();
    let prs = match db::list_pull_requests(&conn, repo.id, status.as_deref()) {
        Ok(v) => v,
        Err(_) => return api_err(500, "db error"),
    };
    let items: Vec<String> = prs.iter().map(|p| pr_json(&conn, p, &project.key)).collect();
    api_json(200, format!("{{\"pull_requests\":[{}]}}", items.join(",")))
}

pub async fn create_pull(state: AppState, req: Request) -> Response {
    let (user, project, repo) = match load_repo_for_api(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let source = match get_str(&map, "source_branch") {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return api_err(400, "source_branch is required"),
    };
    let target = match get_str(&map, "target_branch") {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return api_err(400, "target_branch is required"),
    };
    let title = match get_str(&map, "title") {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return api_err(400, "title is required"),
    };
    let body_text = get_str(&map, "body").unwrap_or_default();
    // Optional cross-repository head: the source branch lives in
    // a fork (same fork network; the caller must be able to write
    // to the head repository's project, on top of the writer role
    // here that load_repo_for_api already enforced).
    let head_req = get_i64(&map, "head_repo_id").unwrap_or(0);
    let cross = head_req != 0 && head_req != repo.id;
    if !cross && source == target {
        return api_err(400, "source_branch and target_branch must differ");
    }
    let disk = state.config.repos_dir.join(&repo.disk_path);
    let head_repo = if cross {
        let conn = state.db.lock().unwrap();
        let head = db::repo_by_id(&conn, head_req).ok().flatten();
        let head = match head {
            Some(h) => h,
            None => return api_err(400, "head repository not found"),
        };
        match db::same_fork_network(&conn, repo.id, head.id) {
            Ok(true) => {}
            _ => {
                return api_err(
                    400,
                    "head repository is not in the same fork network",
                )
            }
        }
        let role = db::member_role(&conn, head.project_id, &user)
            .ok()
            .flatten()
            .unwrap_or_default();
        if role != "admin" && role != "developer" {
            return api_err(403, "write access to the head repository is required");
        }
        Some(head)
    } else {
        None
    };
    let branches = git_ops::list_branches(&disk);
    if !branches.contains(&target) {
        return api_err(400, "branch not found");
    }
    let source_tip = match &head_repo {
        Some(head) => {
            let head_disk = state.config.repos_dir.join(&head.disk_path);
            if !git_ops::list_branches(&head_disk).contains(&source) {
                return api_err(400, "branch not found");
            }
            let tmp_ref = format!(
                "refs/pull-heads/tmp-{}-{}",
                user.id,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            let tip = if git_ops::fetch_ref(
                &disk,
                &head_disk,
                &format!("refs/heads/{source}"),
                &tmp_ref,
            ) {
                git_ops::ref_tip(&disk, &tmp_ref)
            } else {
                None
            };
            let _ = git_ops::delete_ref(&disk, &tmp_ref);
            tip
        }
        None => {
            if !branches.contains(&source) {
                return api_err(400, "branch not found");
            }
            git_ops::branch_tip(&disk, &source)
        }
    };
    // Same "has changes" check as the web UI.
    let has_changes = match (source_tip, git_ops::branch_tip(&disk, &target)) {
        (Some(s), Some(t)) => {
            git_ops::merge_base(&disk, &t, &s).map(|mb| mb != s).unwrap_or(false)
        }
        _ => false,
    };
    if !has_changes {
        return api_err(400, "no changes between branches");
    }
    let conn = state.db.lock().unwrap();
    let dup = if cross {
        db::open_cross_pr_exists(&conn, repo.id, head_req, &source, &target)
            .unwrap_or(false)
    } else {
        db::open_pr_exists(&conn, repo.id, &source, &target).unwrap_or(false)
    };
    if dup {
        return api_err(409, "an open pull request already exists for this branch pair");
    }
    let pr_id = match db::create_pull_request(
        &conn,
        repo.id,
        &source,
        &target,
        &title,
        &body_text,
        user.id,
    ) {
        Ok(id) => id,
        Err(_) => return api_err(500, "db error"),
    };
    if cross {
        let _ = db::set_pr_head_repo(&conn, pr_id, head_req);
    }
    // Optional draft flag. Absent means a normal,
    // immediately reviewable PR — the AI worker's behavior is
    // unchanged.
    if get_bool(&map, "draft") == Some(true) {
        let _ = db::set_pr_draft(&conn, pr_id, true);
    }
    // Mutual issue links from `Refs #n` (or `Closes #n`) in the body,
    // exactly as the web creation path does.
    for (number, _closes) in crate::git_http::scan_issue_refs(&body_text) {
        if let Ok(Some(issue)) = db::issue_by_number(&conn, project.id, number) {
            let _ = db::link_pr_issue(&conn, pr_id, issue.id);
        }
    }
    crate::sarutahiko::emit(crate::sarutahiko::Event::pull(
        "pull.created",
        project.id,
        user.id,
        pr_id,
    ));
    crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::pull(
        "pull_request.created",
        project.id,
        user.id,
        pr_id,
    ));
    let loaded = db::pr_by_id(&conn, pr_id).ok().flatten();
    let body = loaded.as_ref().map(|pr| pr_json(&conn, pr, &project.key));
    drop(conn);
    match (loaded, body) {
        (Some(pr), Some(body)) => {
            // CI trigger: a new PR runs its pipeline for
            // the source tip when the config opts in.
            crate::hayatama::on_pr_changed(&state, &pr, user.id);
            api_json(201, body)
        }
        _ => api_err(500, "db error"),
    }
}

pub async fn get_pull(state: AppState, req: Request) -> Response {
    let (_user, project, _repo, pr) = match load_pr_for_api(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    let mut body = pr_json(&conn, &pr, &project.key);
    body.pop(); // drop trailing '}' to append comments
    let comments = db::list_pr_comments(&conn, pr.id).unwrap_or_default();
    let items: Vec<String> = comments.iter().map(|c| pr_comment_json(&conn, c)).collect();
    body.push_str(&format!(",\"comments\":[{}]}}", items.join(",")));
    api_json(200, body)
}

pub async fn create_pull_comment(state: AppState, req: Request) -> Response {
    let (user, project, repo, pr) = match load_pr_for_api(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if pr.status != "open" {
        return api_err(400, "pull request is not open");
    }
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let raw_text = get_str(&map, "body").unwrap_or_default();
    let kind = get_str(&map, "kind").unwrap_or_else(|| "comment".to_string());
    if !["comment", "approve", "request_changes"].contains(&kind.as_str()) {
        return api_err(400, "kind must be comment, approve or request_changes");
    }
    let path = match get_str(&map, "path") {
        Some(p) if !p.trim().is_empty() => Some(p.trim().to_string()),
        _ => None,
    };
    let line = get_i64(&map, "line").filter(|n| *n > 0);
    if line.is_some() && path.is_none() {
        return api_err(400, "line requires path");
    }
    // Quick actions include `/draft` and `/ready`.
    // Action lines in a general comment act on the PR
    // and are not stored as comment text.
    let qa = if kind == "comment" && path.is_none() {
        crate::pulls_web::split_pr_quick_actions(&raw_text)
    } else {
        crate::pulls_web::PrQuickActions {
            remaining: raw_text.trim().to_string(),
            close: false,
            draft: None,
        }
    };
    let text = qa.remaining.clone();
    if text.is_empty() && !qa.close && qa.draft.is_none() {
        return api_err(400, "body is required");
    }
    let mut created: Option<db::PrComment> = None;
    {
        let conn = state.db.lock().unwrap();
        if !text.is_empty() {
            match db::add_pr_comment(
                &conn,
                pr.id,
                user.id,
                path.as_deref(),
                line,
                &kind,
                &text,
            ) {
                Ok(cid) => {
                    created = db::list_pr_comments(&conn, pr.id)
                        .unwrap_or_default()
                        .into_iter()
                        .find(|c| c.id == cid);
                    // Notifications: mentions in the
                    // comment text.
                    if kind == "comment" {
                        crate::kotoshironushi::mentions_pr(&state, &conn, &pr, &user, &text);
                    }
                    // Verdicts record the reviewed head for the
                    // "since last review" diff.
                    if path.is_none()
                        && (kind == "approve" || kind == "request_changes")
                    {
                        let disk = state.config.repos_dir.join(&repo.disk_path);
                        let head_repo = db::pr_head_repo(&conn, pr.id).ok().flatten();
                        if let Some(head) = crate::pulls_web::source_tip_for(
                            &state.config.repos_dir,
                            &disk,
                            head_repo.as_ref(),
                            &pr,
                        ) {
                            let _ = db::set_review_mark(&conn, pr.id, user.id, &head);
                        }
                    }
                }
                Err(_) => return api_err(500, "db error"),
            }
        }
        crate::pulls_web::apply_pr_quick_actions(&conn, &pr, &qa);
    }
    // An approval may complete an armed auto-merge.
    if kind == "approve" {
        crate::pulls_web::attempt_auto_merge(&state, pr.id);
    }
    match created {
        Some(c) => {
            let conn = state.db.lock().unwrap();
            api_json(201, pr_comment_json(&conn, &c))
        }
        // Command-only comment (e.g. just "/close"): answer with
        // the PR itself.
        None => {
            let conn = state.db.lock().unwrap();
            match db::pr_by_id(&conn, pr.id) {
                Ok(Some(fresh)) => api_json(200, pr_json(&conn, &fresh, &project.key)),
                _ => api_err(500, "db error"),
            }
        }
    }
}

pub async fn merge_pull(state: AppState, req: Request) -> Response {
    let (user, project, repo, pr) = match load_pr_for_api(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Mergeability is decided by db::merge_check — the
    // same function the web UI and the auto-merge attempt use. AI
    // merging disabled for the project stays a 403 (DESIGN.md 5.7).
    let disk = state.config.repos_dir.join(&repo.disk_path);
    // Refresh the (possibly cross-repository) head before the
    // shared mergeability decision reads it.
    let source_tip = crate::pulls_web::pr_source_tip(&state, &pr, &disk);
    let check = {
        let conn = state.db.lock().unwrap();
        match db::merge_check(&conn, &pr, &project, &user, &disk) {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        }
    };
    for blocker in &check.blockers {
        match blocker {
            db::MergeBlocker::AiMergeDisabled => {
                return api_err(403, "AI merging is disabled for this project");
            }
            db::MergeBlocker::NotOpen => {
                return api_err(400, "pull request is not open");
            }
            db::MergeBlocker::Draft => {
                return api_err(409, "pull request is a draft");
            }
            db::MergeBlocker::ApprovalsMissing { have, need } => {
                return api_err(
                    409,
                    &format!("not enough approvals ({have} / {need})"),
                );
            }
            db::MergeBlocker::CiPending => {
                return api_err(
                    409,
                    "CI is required and has not succeeded yet for this commit",
                );
            }
            db::MergeBlocker::CiFailed => {
                return api_err(
                    409,
                    "CI is required and the latest pipeline for this commit did not succeed",
                );
            }
        }
    }
    // Body is optional; {"method": "merge" | "squash"} when present.
    let raw = String::from_utf8_lossy(req.body()).to_string();
    let method = if raw.trim().is_empty() {
        "merge".to_string()
    } else {
        match parse_object(&raw) {
            Some(map) => match get_str(&map, "method") {
                Some(m) if m == "merge" || m == "squash" => m,
                Some(_) => return api_err(400, "method must be merge or squash"),
                None => "merge".to_string(),
            },
            None => return api_err(400, "invalid JSON body"),
        }
    };
    let merge_result = match &source_tip {
        Some(tip) => perform_merge_for(&disk, &pr, &method, &user, tip),
        None => Err(MergeFail::Failed),
    };
    match merge_result {
        Ok(new_commit) => {
            let body = {
                let conn = state.db.lock().unwrap();
                let _ = db::clear_auto_merge(&conn, pr.id);
                if db::set_pr_merged(&conn, pr.id, user.id, &method).is_err() {
                    return api_err(500, "db error");
                }
                match db::pr_by_id(&conn, pr.id) {
                    Ok(Some(fresh)) => Some(pr_json(&conn, &fresh, &project.key)),
                    _ => None,
                }
            };
            crate::sarutahiko::emit(crate::sarutahiko::Event::pull(
                "pull.merged",
                project.id,
                user.id,
                pr.id,
            ));
            crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::pull(
                "pull_request.merged",
                project.id,
                user.id,
                pr.id,
            ));
            // CI trigger: merges bypass receive-pack, so
            // the push pipeline for the target branch starts here.
            crate::hayatama::on_merge_completed(&state, &pr, &new_commit, &user);
            // Automation: PR-merge transition rules.
            crate::automation::on_pr_merged(&state, &pr, &user);
            match body {
                Some(body) => api_json(200, body),
                None => api_err(500, "db error"),
            }
        }
        Err(kind) => match kind {
            MergeFail::Conflict => api_err(409, "merge conflict"),
            MergeFail::NoChanges => api_err(409, "no changes to merge"),
            MergeFail::Failed => api_err(500, "merge failed"),
        },
    }
}

// ---------- releases ----------
//
// GitHub Releases equivalent (DESIGN.md 5.43, docs/api.md).
// Creation and every other write require a write role on the
// repository's project; drafts are hidden from read-only members
// on every endpoint, exactly like the web UI. Asset upload takes
// the raw bytes as the request body with the file name in the
// `?name=` query parameter (percent-encoded), the same
// one-file-per-request shape as the CI artifact upload.

use crate::db::{Release, ReleaseAsset};
use crate::releases_web::{self, CreateReleaseError, NewRelease, MAX_ASSET_BYTES};

fn release_asset_json(a: &ReleaseAsset) -> String {
    format!(
        "{{\"id\":{},\"release_id\":{},\"name\":{},\"size\":{},\
         \"download_count\":{},\"content_type\":{},\"created_at\":{}{}}}",
        a.id,
        a.release_id,
        jstr(&a.name),
        a.size,
        a.download_count,
        jstr(&a.content_type),
        a.created_at,
        crate::web::iso_field("created_at", a.created_at)
    )
}

fn release_json(conn: &db::Connection, r: &Release, project_key: &str) -> String {
    let author = db::user_by_id(conn, r.author_id)
        .ok()
        .flatten()
        .map(|u| u.login);
    let assets: Vec<String> = db::list_release_assets(conn, r.id)
        .unwrap_or_default()
        .iter()
        .map(release_asset_json)
        .collect();
    // Drafts report no publish time (GitHub does the same), even
    // if the row still carries the stamp of an earlier publish.
    let published_at = if r.is_draft { 0 } else { r.published_at };
    format!(
        "{{\"id\":{},\"repository_id\":{},\"project_key\":{},\"tag_name\":{},\
         \"name\":{},\"body\":{},\"draft\":{},\"prerelease\":{},\
         \"author_id\":{},\"author\":{},\
         \"created_at\":{},\"updated_at\":{},\"published_at\":{},\"assets\":[{}]{}{}{}}}",
        r.id,
        r.repo_id,
        jstr(project_key),
        jstr(&r.tag_name),
        jstr(&r.name),
        jstr(&r.body),
        r.is_draft,
        r.is_prerelease,
        r.author_id,
        jopt_str(&author),
        r.created_at,
        r.updated_at,
        published_at,
        assets.join(","),
        crate::web::iso_field("created_at", r.created_at),
        crate::web::iso_field("updated_at", r.updated_at),
        crate::web::iso_field("published_at", published_at)
    )
}

/// `load_repo_for_api` plus the caller's role, in one auth pass
/// (the release endpoints need the role for draft visibility,
/// which the pull-request loader does not).
fn load_repo_role(
    state: &AppState,
    req: &Request,
    write: bool,
) -> Result<(User, db::Project, Repository, String), Response> {
    let (user, project, repo) = load_repo_for_api(state, req, write)?;
    let role = {
        let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
        db::member_role(&conn, project.id, &user)
            .map_err(|_| api_err(500, "db error"))?
            .unwrap_or_default()
    };
    Ok((user, project, repo, role))
}

/// Load the release named by `:release_id` under the already
/// loaded repository, enforcing draft visibility for `role`.
fn load_release_for_api(
    state: &AppState,
    repo: &Repository,
    role: &str,
    req: &Request,
) -> Result<Release, Response> {
    let release_id: i64 = req
        .param("release_id")
        .unwrap_or("")
        .parse()
        .map_err(|_| api_err(404, "release not found"))?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let release = db::release_by_id(&conn, release_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "release not found"))?;
    if release.repo_id != repo.id || !releases_web::release_visible(&release, role) {
        return Err(api_err(404, "release not found"));
    }
    Ok(release)
}

pub async fn list_releases(state: AppState, req: Request) -> Response {
    let (_user, project, repo, role) = match load_repo_role(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    let releases = match db::list_releases(&conn, repo.id) {
        Ok(v) => v,
        Err(_) => return api_err(500, "db error"),
    };
    let items: Vec<String> = releases
        .iter()
        .filter(|r| releases_web::release_visible(r, &role))
        .map(|r| release_json(&conn, r, &project.key))
        .collect();
    api_json(200, format!("{{\"releases\":[{}]}}", items.join(",")))
}

pub async fn create_release(state: AppState, req: Request) -> Response {
    let (user, project, repo, _role) = match load_repo_role(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let tag_name = match get_str(&map, "tag_name") {
        Some(t) if !t.trim().is_empty() => t,
        _ => return api_err(400, "tag_name is required"),
    };
    let input = NewRelease {
        tag_name,
        name: get_str(&map, "name").unwrap_or_default(),
        body: get_str(&map, "body").unwrap_or_default(),
        draft: get_bool(&map, "draft").unwrap_or(false),
        prerelease: get_bool(&map, "prerelease").unwrap_or(false),
        target_commitish: get_str(&map, "target_commitish").unwrap_or_default(),
    };
    let disk = state.config.repos_dir.join(&repo.disk_path);
    match releases_web::create_release(&state, &repo, &disk, user.id, &input) {
        Ok(release) => {
            let conn = state.db.lock().unwrap();
            api_json(201, release_json(&conn, &release, &project.key))
        }
        Err(CreateReleaseError::Duplicate) => {
            api_err(422, "a release already exists for this tag")
        }
        Err(CreateReleaseError::InvalidTag) => api_err(400, "invalid tag name"),
        Err(CreateReleaseError::TargetMissing) => {
            api_err(400, "tag or target_commitish does not resolve to a commit")
        }
        Err(CreateReleaseError::Db) => api_err(500, "db error"),
    }
}

pub async fn get_release(state: AppState, req: Request) -> Response {
    let (_user, project, repo, role) = match load_repo_role(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let release = match load_release_for_api(&state, &repo, &role, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    api_json(200, release_json(&conn, &release, &project.key))
}

pub async fn get_release_by_tag(state: AppState, req: Request) -> Response {
    let (_user, project, repo, role) = match load_repo_role(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let tag = req.param("tag").unwrap_or("").to_string();
    let conn = state.db.lock().unwrap();
    let release = match db::release_by_tag(&conn, repo.id, &tag) {
        Ok(Some(r)) if releases_web::release_visible(&r, &role) => r,
        Ok(_) => return api_err(404, "release not found"),
        Err(_) => return api_err(500, "db error"),
    };
    api_json(200, release_json(&conn, &release, &project.key))
}

pub async fn update_release(state: AppState, req: Request) -> Response {
    let (_user, project, repo, role) = match load_repo_role(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let release = match load_release_for_api(&state, &repo, &role, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let map = match parse_object(&body) {
        Some(m) => m,
        None => return api_err(400, "invalid JSON body"),
    };
    let tag_name = get_str(&map, "tag_name").unwrap_or_else(|| release.tag_name.clone());
    if !git_ops::valid_tag_name(tag_name.trim()) {
        return api_err(400, "invalid tag name");
    }
    let name = get_str(&map, "name").unwrap_or_else(|| release.name.clone());
    let body_text = get_str(&map, "body").unwrap_or_else(|| release.body.clone());
    let draft = get_bool(&map, "draft").unwrap_or(release.is_draft);
    let prerelease = get_bool(&map, "prerelease").unwrap_or(release.is_prerelease);
    let conn = state.db.lock().unwrap();
    match db::update_release(
        &conn,
        release.id,
        tag_name.trim(),
        &name,
        &body_text,
        draft,
        prerelease,
    ) {
        Ok(()) => {
            let updated = db::release_by_id(&conn, release.id)
                .ok()
                .flatten()
                .unwrap_or(release);
            api_json(200, release_json(&conn, &updated, &project.key))
        }
        Err(e) if e.to_string().contains("UNIQUE") => {
            api_err(422, "a release already exists for this tag")
        }
        Err(_) => api_err(500, "db error"),
    }
}

pub async fn delete_release(state: AppState, req: Request) -> Response {
    let (_user, _project, repo, role) = match load_repo_role(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let release = match load_release_for_api(&state, &repo, &role, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        if db::delete_release(&conn, release.id).is_err() {
            return api_err(500, "db error");
        }
    }
    releases_web::remove_asset_dir(&state.config.data_dir, release.id);
    api_json(200, "{}".to_string())
}

pub async fn list_release_assets(state: AppState, req: Request) -> Response {
    let (_user, _project, repo, role) = match load_repo_role(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let release = match load_release_for_api(&state, &repo, &role, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let conn = state.db.lock().unwrap();
    let assets = match db::list_release_assets(&conn, release.id) {
        Ok(v) => v,
        Err(_) => return api_err(500, "db error"),
    };
    let items: Vec<String> = assets.iter().map(release_asset_json).collect();
    api_json(200, format!("{{\"assets\":[{}]}}", items.join(",")))
}

pub async fn upload_release_asset(state: AppState, req: Request) -> Response {
    let (_user, _project, repo, role) = match load_repo_role(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let release = match load_release_for_api(&state, &repo, &role, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let raw_name = req
        .query_get("name")
        .map(|s| s.to_string())
        .or_else(|| req.headers.get("x-asset-name").map(|s| s.to_string()))
        .unwrap_or_default();
    if raw_name.trim().is_empty() {
        return api_err(400, "asset name is required (?name=)");
    }
    let name = releases_web::sanitize_asset_name(&raw_name);
    let body = req.body();
    if body.is_empty() {
        return api_err(400, "empty asset body");
    }
    if body.len() > MAX_ASSET_BYTES {
        return api_err(413, "asset exceeds the per-file size limit");
    }
    let content_type = req
        .headers
        .get("content-type")
        .unwrap_or("application/octet-stream")
        .to_string();
    match releases_web::store_asset(&state, release.id, &name, &content_type, body) {
        Ok(asset) => api_json(201, release_asset_json(&asset)),
        Err(_) => api_err(500, "could not store asset"),
    }
}

pub async fn download_release_asset(state: AppState, req: Request) -> Response {
    let (_user, _project, repo, role) = match load_repo_role(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let release = match load_release_for_api(&state, &repo, &role, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let asset = match load_asset_for_api(&state, &repo, &release, &req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    releases_web::serve_asset(&state, &asset).await
}

pub async fn delete_release_asset(state: AppState, req: Request) -> Response {
    let (_user, _project, repo, role) = match load_repo_role(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let release = match load_release_for_api(&state, &repo, &role, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let asset = match load_asset_for_api(&state, &repo, &release, &req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        if db::delete_release_asset(&conn, asset.id).is_err() {
            return api_err(500, "db error");
        }
    }
    let path = releases_web::asset_abs_path(&state.config.data_dir, release.id, asset.id);
    let _ = std::fs::remove_file(path);
    api_json(200, "{}".to_string())
}

fn load_asset_for_api(
    state: &AppState,
    _repo: &Repository,
    release: &Release,
    req: &Request,
) -> Result<ReleaseAsset, Response> {
    let asset_id: i64 = req
        .param("asset_id")
        .unwrap_or("")
        .parse()
        .map_err(|_| api_err(404, "asset not found"))?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    db::release_asset_by_id(&conn, asset_id)
        .map_err(|_| api_err(500, "db error"))?
        .filter(|a| a.release_id == release.id)
        .ok_or_else(|| api_err(404, "asset not found"))
}

/// GET /api/v1/repos/:id/archive?ref=<ref>&format=zip|tar.gz —
/// the source archive of any ref, streamed from `git archive`
/// (the API counterpart of the web "Download ZIP").
pub async fn download_archive(state: AppState, req: Request) -> Response {
    let (_user, _project, repo, _role) = match load_repo_role(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let refname = req
        .query_get("ref")
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| repo.default_branch.clone());
    let format = if req.query_get("format") == Some("tar.gz") {
        "tar.gz"
    } else {
        "zip"
    };
    let disk = state.config.repos_dir.join(&repo.disk_path);
    let sha = match git_ops::resolve_commit(&disk, &refname) {
        Some(s) => s,
        None => return api_err(404, "ref not found"),
    };
    let (prefix, filename) = releases_web::archive_names(&repo.name, &refname, format);
    releases_web::archive_response(&disk, &sha, format, &prefix, &filename).await
}
