//! Authentication helpers: argon2id password hashing, session/API tokens
//! (stored as SHA-256 hashes), double-submit CSRF tokens and failure
//! rate limiters (web login, plus git/API Basic auth).

use kunitokotachi::{Headers, Request};
use argon2::password_hash::{rand_core::OsRng, PasswordHash, SaltString};
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::db::{self, User};
use crate::AppState;

pub const SESSION_COOKIE: &str = "okuninushi_session";
pub const CSRF_COOKIE: &str = "okuninushi_csrf";
pub const SESSION_TTL_SECS: i64 = 7 * 24 * 3600;

pub fn hash_password(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

pub fn verify_password(password: &str, stored_hash: &str) -> bool {
    match PasswordHash::new(stored_hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

/// Random hex token (32 bytes of entropy).
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

// ---------- cookies ----------

pub fn cookie_value(headers: &Headers, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            if k == name {
                return Some(v.to_string());
            }
        }
    }
    None
}

pub fn session_cookie_header(token: &str, secure: bool) -> String {
    // `Secure` is set only when the request effectively arrived over
    // HTTPS (see request_is_https): behind ukihashi that is always the
    // case, while a direct plain-HTTP deployment (closed LAN) keeps
    // working without it. docs/security.md R-3.
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECS}{secure}"
    )
}

pub fn clear_session_cookie_header(secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure}")
}

pub fn csrf_cookie_header(token: &str) -> String {
    // Not HttpOnly on purpose: the double-submit pattern renders this value
    // into forms server-side; keeping it readable is harmless because the
    // check compares cookie vs. form field, both of which an attacker on
    // another origin can neither read nor set together.
    format!("{CSRF_COOKIE}={token}; Path=/; SameSite=Lax; Max-Age={SESSION_TTL_SECS}")
}

// ---------- current user / csrf ----------

pub fn current_user(state: &AppState, headers: &Headers) -> Option<User> {
    let raw = cookie_value(headers, SESSION_COOKIE)?;
    let conn = state.db.lock().ok()?;
    let uid = db::session_user_id(&conn, &sha256_hex(&raw)).ok()??;
    let mut user = db::user_by_id(&conn, uid).ok()??;
    // A disabled account resolves to "signed out" even
    // with a live session cookie: disabling takes effect at once.
    if !db::user_is_active(&conn, user.id).ok()? {
        return None;
    }
    db::set_journal_actor(&conn, &user);
    // The layout badges the header's notification link
    // with the unread count; fill it in here, the one place every
    // HTML page's user comes from.
    user.unread_notifications = db::unread_notification_count(&conn, user.id).unwrap_or(0);
    Some(user)
}

pub fn csrf_token(headers: &Headers) -> String {
    cookie_value(headers, CSRF_COOKIE).unwrap_or_default()
}

/// Double-submit CSRF check for web form POSTs.
pub fn csrf_valid(headers: &Headers, form_token: &str) -> bool {
    let cookie = csrf_token(headers);
    !cookie.is_empty() && !form_token.is_empty() && cookie == form_token
}

// ---------- client address / proxy trust ----------
//
// okuninushi normally sits behind ukihashi on the same host, so the TCP
// peer is always the proxy. `X-Forwarded-For` is honored ONLY when
// the direct peer is listed in `OKUNINUSHI_TRUSTED_PROXIES`: a client
// that can reach okuninushi directly (or through an untrusted hop) can
// put anything in that header, so trusting it unconditionally would
// let attackers rotate fake addresses and defeat every IP-keyed
// rate limit below. When the peer is trusted, the LAST entry of the
// chain is used: ukihashi appends the address it actually saw at the
// end, while everything to its left is client-supplied and ignored.
// docs/security.md R-1.

/// True when the direct TCP peer is a configured trusted proxy.
pub fn peer_is_trusted_proxy(state: &AppState, req: &Request) -> bool {
    state.config.trusted_proxies.contains(&req.remote_addr.ip())
}

/// The client address used for rate limiting and logging: the real
/// client IP when the request came through a trusted proxy, the TCP
/// peer address otherwise.
pub fn client_ip(state: &AppState, req: &Request) -> String {
    if peer_is_trusted_proxy(state, req) {
        if let Some(xff) = req.headers.get("x-forwarded-for") {
            if let Some(last) = xff.rsplit(',').next() {
                if let Ok(ip) = last.trim().parse::<std::net::IpAddr>() {
                    return ip.to_string();
                }
            }
        }
    }
    req.remote_addr.ip().to_string()
}

/// True when the request effectively arrived over HTTPS: either the
/// direct peer is a trusted proxy reporting `X-Forwarded-Proto:
/// https` (ukihashi terminates TLS and always sets this), or — for
/// the loopback-only direct case — never (okuninushi itself speaks plain
/// HTTP). Used to decide the session cookie's `Secure` attribute.
pub fn request_is_https(state: &AppState, req: &Request) -> bool {
    peer_is_trusted_proxy(state, req)
        && req
            .headers
            .get("x-forwarded-proto")
            .map(|v| v.trim().eq_ignore_ascii_case("https"))
            .unwrap_or(false)
}

// ---------- failure rate limiters ----------

const WINDOW: Duration = Duration::from_secs(15 * 60);

/// Sliding-window failure counter keyed by an arbitrary string.
/// Two instances are used (see AppState): the web login limiter
/// (key = client IP, 10 failures) and the git/API Basic-auth limiter
/// (key = `client-ip|login`, 20 failures — higher because git
/// clients issue several authenticated requests per operation and
/// credential helpers may retry; docs/security.md R-2).
pub struct LoginLimiter {
    max_failures: usize,
    failures: Mutex<HashMap<String, Vec<Instant>>>,
}

impl Default for LoginLimiter {
    fn default() -> Self {
        LoginLimiter::with_limit(10)
    }
}

impl LoginLimiter {
    pub fn with_limit(max_failures: usize) -> Self {
        LoginLimiter {
            max_failures,
            failures: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_blocked(&self, key: &str) -> bool {
        let mut map = self.failures.lock().unwrap();
        let entry = map.entry(key.to_string()).or_default();
        entry.retain(|t| t.elapsed() < WINDOW);
        entry.len() >= self.max_failures
    }

    pub fn record_failure(&self, key: &str) {
        let mut map = self.failures.lock().unwrap();
        map.entry(key.to_string()).or_default().push(Instant::now());
    }

    pub fn clear(&self, key: &str) {
        self.failures.lock().unwrap().remove(key);
    }
}

// ---------- validation ----------

/// Login / project key / repository name: lowercase letters, digits, '-', '_'.
/// Must not start with '-' or '.'.
pub fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

pub const RESERVED_KEYS: &[&str] = &[
    "login", "register", "logout", "projects", "settings", "admin", "api", "new", "assets",
];

// ---------- API token scopes ----------

/// Effective capability of an API token, derived from its stored
/// `scopes` string. Enforcement points: the REST API
/// (`api::api_user`) and git transport (`git_http::authorize`).
///
/// Compatibility policy: the legacy token scopes column was
/// stored but never enforced, and the only values ever issued were
/// `"git"` (web UI) and `""` (AI worker bootstrap). To guarantee no
/// existing token changes behavior, ONLY an exact single value of
/// `"read"` or `"git-only"` restricts a token; every other stored
/// value — `"git"`, `""`, `"full"`, unknown or mixed values — means
/// Full. Scope restrictions require an explicit restricted value
/// when issuing a token.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TokenScope {
    Full,
    ReadOnly,
    GitOnly,
}

pub fn token_scope(scopes: &str) -> TokenScope {
    let parts: Vec<String> = scopes
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() == 1 && parts[0] == "read" {
        TokenScope::ReadOnly
    } else if parts.len() == 1 && parts[0] == "git-only" {
        TokenScope::GitOnly
    } else {
        TokenScope::Full
    }
}

#[cfg(test)]
mod tests {
    use super::{token_scope, TokenScope};

    #[test]
    fn legacy_scope_values_stay_full() {
        // Legacy values must retain full access.
        assert_eq!(token_scope("git"), TokenScope::Full);
        assert_eq!(token_scope(""), TokenScope::Full);
        assert_eq!(token_scope("full"), TokenScope::Full);
        assert_eq!(token_scope("something-else"), TokenScope::Full);
        assert_eq!(token_scope("read,write"), TokenScope::Full);
    }

    #[test]
    fn restricted_scopes_parse_exactly() {
        assert_eq!(token_scope("read"), TokenScope::ReadOnly);
        assert_eq!(token_scope(" Read "), TokenScope::ReadOnly);
        assert_eq!(token_scope("git-only"), TokenScope::GitOnly);
        assert_eq!(token_scope("GIT-ONLY"), TokenScope::GitOnly);
    }
}
