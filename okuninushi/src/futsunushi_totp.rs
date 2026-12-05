//! Two-factor authentication with TOTP (RFC 6238).
//!
//! The cryptography is implemented here from the specifications —
//! SHA-1 (FIPS 180-1), HMAC (RFC 2104), HOTP (RFC 4226) and TOTP
//! (RFC 6238) — because the workspace deliberately keeps its
//! dependency set minimal (the same reason the CI config parser and
//! the holiday JSON parser are hand-rolled). Verification accepts
//! the previous, current and next 30-second step (±1 step of clock
//! skew). Codes are 6 digits.
//!
//! Enrollment flow (all under /settings/totp, signed-in user only):
//!   1. POST begin    — a fresh secret is generated and stored
//!      *unconfirmed*; the setup page shows it (base32 + otpauth://
//!      URI) exactly during this enrollment.
//!   2. POST confirm  — the user proves possession with a valid
//!      code; the row is confirmed and 10 recovery codes are
//!      issued, shown exactly once (only SHA-256 hashes are kept).
//!   3. POST disable  — requires the current password AND a valid
//!      code (or recovery code); everything is deleted.
//! The secret is never displayed again after enrollment, and there
//! is deliberately no admin reset: only the account owner can
//! disable their own second factor.
//!
//! Login flow: after the password check succeeds, a user with a
//! confirmed TOTP row gets a short-lived login challenge (5 min,
//! `login_challenges`, token in an HttpOnly cookie) instead of a
//! session; POST /login/totp trades a valid code (or an unused
//! recovery code) for the real session. Git/API Basic auth is not
//! TOTP-gated: git clients cannot answer a challenge, and API
//! tokens are the separate, revocable credential for automation.

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::db;
use crate::i18n;
use crate::web::{self, esc, FormError};
use crate::AppState;

// ---------- SHA-1 (FIPS 180-1) ----------

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

// ---------- HMAC-SHA1 (RFC 2104) ----------

fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha1(key);
        block[..20].copy_from_slice(&hashed);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + msg.len());
    inner.extend(block.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(msg);
    let inner_hash = sha1(&inner);
    let mut outer = Vec::with_capacity(64 + 20);
    outer.extend(block.iter().map(|b| b ^ 0x5c));
    outer.extend_from_slice(&inner_hash);
    sha1(&outer)
}

// ---------- base32 (RFC 4648, no padding) ----------

const B32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(5) {
        let mut buf = [0u8; 5];
        buf[..chunk.len()].copy_from_slice(chunk);
        let n = u64::from_be_bytes([
            0, 0, 0, buf[0], buf[1], buf[2], buf[3], buf[4],
        ]);
        let chars = match chunk.len() {
            1 => 2,
            2 => 4,
            3 => 5,
            4 => 7,
            _ => 8,
        };
        for i in 0..chars {
            let shift = 35 - 5 * i;
            out.push(B32[((n >> shift) & 31) as usize] as char);
        }
    }
    out
}

pub fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut bits: u64 = 0;
    let mut nbits: u32 = 0;
    let mut out = Vec::new();
    for c in s.chars() {
        if c == '=' || c == ' ' || c == '-' {
            continue;
        }
        let v = B32.iter().position(|&b| b as char == c.to_ascii_uppercase())? as u64;
        bits = (bits << 5) | v;
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
        }
    }
    Some(out)
}

// ---------- HOTP / TOTP ----------

/// HOTP (RFC 4226) with 6 digits.
pub fn hotp(secret: &[u8], counter: u64) -> u32 {
    let mac = hmac_sha1(secret, &counter.to_be_bytes());
    let offset = (mac[19] & 0x0f) as usize;
    let binary = ((mac[offset] as u32 & 0x7f) << 24)
        | ((mac[offset + 1] as u32) << 16)
        | ((mac[offset + 2] as u32) << 8)
        | (mac[offset + 3] as u32);
    binary % 1_000_000
}

pub const STEP_SECS: i64 = 30;

/// The 6-digit code for a base32 secret at a point in time.
pub fn totp_at(secret_b32: &str, at_unix: i64) -> Option<String> {
    let key = base32_decode(secret_b32)?;
    let counter = (at_unix / STEP_SECS) as u64;
    Some(format!("{:06}", hotp(&key, counter)))
}

/// Verify a user-entered code against the previous, current and
/// next step (±1 step of clock skew, per the phase spec).
pub fn verify_code(secret_b32: &str, code: &str, at_unix: i64) -> bool {
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    for delta in [-STEP_SECS, 0, STEP_SECS] {
        if let Some(expected) = totp_at(secret_b32, at_unix + delta) {
            if expected == code {
                return true;
            }
        }
    }
    false
}

/// A fresh enrollment secret: 20 random bytes, base32-encoded.
pub fn generate_secret() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 20];
    rand::thread_rng().fill_bytes(&mut bytes);
    base32_encode(&bytes)
}

/// The otpauth:// URI authenticator apps scan / import.
pub fn otpauth_uri(login: &str, secret_b32: &str) -> String {
    format!(
        "otpauth://totp/Okuninushi:{}?secret={}&issuer=Okuninushi&digits=6&period=30",
        web::url_encode(login, false),
        secret_b32
    )
}

/// One recovery code: 10 lowercase hex chars grouped as
/// `xxxxx-xxxxx`. Only its SHA-256 hash is stored.
pub fn generate_recovery_code() -> String {
    let raw = futsunushi::random_token();
    let h = &raw[..10];
    format!("{}-{}", &h[..5], &h[5..])
}

/// Normalize a user-entered recovery code for hashing (case and
/// the grouping dash do not matter).
fn recovery_code_hash(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    futsunushi::sha256_hex(&cleaned)
}

fn recovery_hash_of_plain(plain: &str) -> String {
    let cleaned: String = plain
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    futsunushi::sha256_hex(&cleaned)
}

// ---------- login challenge ----------

pub const CHALLENGE_COOKIE: &str = "okuninushi_totp_challenge";
pub const CHALLENGE_TTL_SECS: i64 = 5 * 60;

fn challenge_cookie_header(raw: &str, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{CHALLENGE_COOKIE}={raw}; Path=/; HttpOnly; SameSite=Lax; Max-Age={CHALLENGE_TTL_SECS}{secure}"
    )
}

fn clear_challenge_cookie_header(secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{CHALLENGE_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure}")
}

/// The user behind the current challenge cookie, if any.
fn challenge_user(state: &AppState, req: &Request) -> Option<db::User> {
    let raw = futsunushi::cookie_value(&req.headers, CHALLENGE_COOKIE)?;
    let conn = state.db.lock().ok()?;
    let uid = db::login_challenge_user(&conn, &futsunushi::sha256_hex(&raw)).ok()??;
    let user = db::user_by_id(&conn, uid).ok()??;
    // A challenge issued before the account was disabled
    // must not complete into a session.
    if !db::user_is_active(&conn, user.id).ok()? {
        return None;
    }
    Some(user)
}

/// Called by the password step of web login when the account has
/// TOTP enabled: issues a challenge and redirects to the code form
/// instead of creating a session.
pub fn begin_challenge(state: &AppState, req: &Request, user: &db::User) -> Response {
    let raw = futsunushi::random_token();
    {
        let conn = state.db.lock().unwrap();
        let _ = db::create_login_challenge(
            &conn,
            &futsunushi::sha256_hex(&raw),
            user.id,
            CHALLENGE_TTL_SECS,
        );
    }
    let secure = futsunushi::request_is_https(state, req);
    Response::redirect("/login/totp")
        .append_header("set-cookie", &challenge_cookie_header(&raw, secure))
}

fn challenge_form(lang: &str, csrf: &str, error: Option<&str>) -> String {
    let err = match error {
        Some(msg) => format!("<p class=\"err\" role=\"alert\">{}</p>", esc(msg)),
        None => String::new(),
    };
    format!(
        "<div class=\"auth-card\"><h1>{}</h1><p>{}</p>{}<form method=\"post\" action=\"/login/totp\" class=\"vform\">{}\
         <p><label>{}<br><input name=\"code\" inputmode=\"text\" autocomplete=\"one-time-code\" required></label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form></div>",
        i18n::t(lang, "totp.challenge.title"),
        i18n::t(lang, "totp.challenge.note"),
        err,
        web::csrf_field(csrf),
        i18n::t(lang, "totp.challenge.code"),
        i18n::t(lang, "totp.challenge.submit")
    )
}

pub async fn challenge_page(state: AppState, req: Request) -> Response {
    if challenge_user(&state, &req).is_none() {
        return web::redirect("/login");
    }
    let lang = i18n::negotiate(req.headers.get("accept-language"));
    let csrf = futsunushi::csrf_token(&req.headers);
    let body = challenge_form(&lang, &csrf, None);
    let title = i18n::t(&lang, "totp.challenge.title");
    web::page_in(&lang, &title, None, &csrf, &body)
}

pub async fn challenge_submit(state: AppState, req: Request) -> Response {
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let ip = futsunushi::client_ip(&state, &req);
    if state.limiter.is_blocked(&ip) {
        let lang = i18n::negotiate(req.headers.get("accept-language"));
        return Response::text(429, &i18n::t(&lang, "login.rate_limited"));
    }
    let Some(user) = challenge_user(&state, &req) else {
        return web::redirect("/login");
    };
    let input = web::field(&form, "code");
    let ok = {
        let conn = state.db.lock().unwrap();
        let code_ok = db::totp_row(&conn, user.id)
            .ok()
            .flatten()
            .map(|t| verify_code(&t.secret, &input, db::now_unix()))
            .unwrap_or(false);
        code_ok
            || db::totp_consume_recovery_code(&conn, user.id, &recovery_code_hash(&input))
                .unwrap_or(false)
    };
    if !ok {
        state.limiter.record_failure(&ip);
        let lang = user.locale.clone();
        let csrf = futsunushi::csrf_token(&req.headers);
        let msg = i18n::t(&lang, "totp.challenge.error");
        let body = challenge_form(&lang, &csrf, Some(&msg));
        let title = i18n::t(&lang, "totp.challenge.title");
        return web::page_in(&lang, &title, None, &csrf, &body);
    }
    state.limiter.clear(&ip);
    // Trade the challenge for a real session.
    let raw_challenge = futsunushi::cookie_value(&req.headers, CHALLENGE_COOKIE).unwrap_or_default();
    let raw_session = futsunushi::random_token();
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_login_challenge(&conn, &futsunushi::sha256_hex(&raw_challenge));
        let _ = db::create_session(
            &conn,
            &futsunushi::sha256_hex(&raw_session),
            user.id,
            futsunushi::SESSION_TTL_SECS,
        );
    }
    let secure = futsunushi::request_is_https(&state, &req);
    Response::redirect("/")
        .append_header(
            "set-cookie",
            &futsunushi::session_cookie_header(&raw_session, secure),
        )
        .append_header("set-cookie", &clear_challenge_cookie_header(secure))
}

// ---------- settings (/settings/totp) ----------

fn settings_crumbs(lang: &str) -> String {
    web::root_crumbs(
        lang,
        vec![
            (i18n::t(lang, "settings.title"), "/settings".to_string()),
            (i18n::t(lang, "totp.title"), "/settings/totp".to_string()),
        ],
    )
}

/// The settings page body in one of its states: off (offer to
/// begin), pending (secret + confirm form), on (status + disable
/// form), or just-confirmed (recovery codes, shown once — the
/// caller passes them in and they are never stored in plain text).
fn render_settings(
    user: &db::User,
    csrf: &str,
    state_kind: &str,
    pending_secret: Option<&str>,
    recovery_codes: Option<&[String]>,
    errors: &[FormError],
) -> Response {
    let lang = &user.locale;
    let mut body = format!(
        "{}<h1>{}</h1>{}",
        settings_crumbs(lang),
        i18n::t(lang, "totp.title"),
        web::error_summary(lang, errors)
    );
    if let Some(codes) = recovery_codes {
        let list: String = codes
            .iter()
            .map(|c| format!("<li><code>{}</code></li>", esc(c)))
            .collect();
        body.push_str(&format!(
            "<div class=\"notice\"><p><strong>{}</strong></p><p>{}</p><ul>{}</ul></div>",
            i18n::t(lang, "totp.recovery.title"),
            i18n::t(lang, "totp.recovery.note"),
            list
        ));
    }
    match state_kind {
        "on" => {
            body.push_str(&format!(
                "<p>{}</p>\
                 <h2>{}</h2>\
                 <form method=\"post\" action=\"/settings/totp/disable\" class=\"vform\">{}\
                 <p><label>{}<br><input type=\"password\" name=\"password\" required></label></p>\
                 <p><label>{}<br><input name=\"code\" required></label></p>\
                 <p><button type=\"submit\" class=\"btn-danger\">{}</button></p></form>",
                i18n::t(lang, "totp.status.on"),
                i18n::t(lang, "totp.disable.title"),
                web::csrf_field(csrf),
                i18n::t(lang, "settings.password.current"),
                i18n::t(lang, "totp.challenge.code"),
                i18n::t(lang, "totp.disable.submit")
            ));
        }
        "pending" => {
            let secret = pending_secret.unwrap_or_default();
            body.push_str(&format!(
                "<p>{}</p>\
                 <p><code>{}</code></p>\
                 <p><small>{}</small></p>\
                 <form method=\"post\" action=\"/settings/totp/confirm\" class=\"vform\">{}\
                 <p><label>{}<br><input name=\"code\" inputmode=\"numeric\" autocomplete=\"one-time-code\" required></label></p>\
                 <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
                i18n::t(lang, "totp.setup.note"),
                esc(secret),
                esc(&otpauth_uri(&user.login, secret)),
                web::csrf_field(csrf),
                i18n::t(lang, "totp.challenge.code"),
                i18n::t(lang, "totp.setup.confirm")
            ));
        }
        _ => {
            body.push_str(&format!(
                "<p>{}</p>\
                 <form method=\"post\" action=\"/settings/totp/begin\">{}\
                 <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
                i18n::t(lang, "totp.status.off"),
                web::csrf_field(csrf),
                i18n::t(lang, "totp.setup.begin")
            ));
        }
    }
    let title = i18n::t(lang, "totp.title");
    web::page(&title, Some(user), csrf, &body)
}

pub async fn settings_page(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let csrf = futsunushi::csrf_token(&req.headers);
    let row = {
        let conn = state.db.lock().unwrap();
        db::totp_row(&conn, user.id).ok().flatten()
    };
    match row {
        Some(t) if t.confirmed_at > 0 => {
            render_settings(&user, &csrf, "on", None, None, &[])
        }
        Some(t) => render_settings(&user, &csrf, "pending", Some(&t.secret), None, &[]),
        None => render_settings(&user, &csrf, "off", None, None, &[]),
    }
}

pub async fn begin_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let secret = generate_secret();
    {
        let conn = state.db.lock().unwrap();
        let _ = db::totp_begin(&conn, user.id, &secret);
    }
    web::redirect("/settings/totp")
}

pub async fn confirm_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let csrf = futsunushi::csrf_token(&req.headers);
    let code = web::field(&form, "code");
    let row = {
        let conn = state.db.lock().unwrap();
        db::totp_row(&conn, user.id).ok().flatten()
    };
    let Some(row) = row else {
        return web::redirect("/settings/totp");
    };
    if row.confirmed_at > 0 {
        return web::redirect("/settings/totp");
    }
    if !verify_code(&row.secret, &code, db::now_unix()) {
        let errors = vec![FormError::field(
            "code",
            i18n::t(&user.locale, "totp.challenge.error"),
        )];
        return render_settings(&user, &csrf, "pending", Some(&row.secret), None, &errors);
    }
    // Confirmed: issue the one-time recovery codes.
    let plain: Vec<String> = (0..10).map(|_| generate_recovery_code()).collect();
    let hashes: Vec<String> = plain.iter().map(|c| recovery_hash_of_plain(c)).collect();
    {
        let conn = state.db.lock().unwrap();
        let _ = db::totp_confirm(&conn, user.id);
        let _ = db::totp_set_recovery_codes(&conn, user.id, &hashes);
    }
    render_settings(&user, &csrf, "on", None, Some(&plain), &[])
}

pub async fn disable_submit(state: AppState, req: Request) -> Response {
    let user = match web::require_user(&state, &req.headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &web::field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let csrf = futsunushi::csrf_token(&req.headers);
    let password = web::field(&form, "password");
    let code = web::field(&form, "code");
    let stored = {
        let conn = state.db.lock().unwrap();
        db::user_by_id(&conn, user.id)
            .ok()
            .flatten()
            .map(|u| u.password_hash)
            .unwrap_or_default()
    };
    let pw_ok = futsunushi::verify_password(&password, &stored);
    let code_ok = {
        let conn = state.db.lock().unwrap();
        let totp_ok = db::totp_row(&conn, user.id)
            .ok()
            .flatten()
            .map(|t| verify_code(&t.secret, &code, db::now_unix()))
            .unwrap_or(false);
        totp_ok
            || db::totp_consume_recovery_code(&conn, user.id, &recovery_code_hash(&code))
                .unwrap_or(false)
    };
    if !pw_ok || !code_ok {
        let errors = vec![FormError::global(i18n::t(
            &user.locale,
            "totp.disable.error",
        ))];
        return render_settings(&user, &csrf, "on", None, None, &errors);
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = db::totp_delete(&conn, user.id);
    }
    web::redirect("/settings/totp")
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 4226 Appendix D: secret is the ASCII string
    // "12345678901234567890".
    const RFC_SECRET: &[u8] = b"12345678901234567890";

    #[test]
    fn sha1_known_vectors() {
        assert_eq!(
            hex::encode(sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex::encode(sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex::encode(sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn hotp_rfc4226_vectors() {
        let expected = [
            755224, 287082, 359152, 969429, 338314, 254676, 287922, 162583, 399871, 520489,
        ];
        for (counter, want) in expected.iter().enumerate() {
            assert_eq!(hotp(RFC_SECRET, counter as u64), *want, "counter {counter}");
        }
    }

    #[test]
    fn totp_rfc6238_vectors() {
        // RFC 6238 Appendix B (SHA-1, 8-digit values 94287082 /
        // 07081804 / 69279037); the 6-digit codes are their
        // mod-10^6 forms. The secret is base32 of the RFC seed.
        let b32 = base32_encode(RFC_SECRET);
        assert_eq!(totp_at(&b32, 59).as_deref(), Some("287082"));
        assert_eq!(totp_at(&b32, 1111111109).as_deref(), Some("081804"));
        assert_eq!(totp_at(&b32, 1234567890).as_deref(), Some("005924"));
        assert_eq!(totp_at(&b32, 2000000000).as_deref(), Some("279037"));
    }

    #[test]
    fn base32_round_trip() {
        for raw in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar", RFC_SECRET] {
            let enc = base32_encode(raw);
            assert_eq!(base32_decode(&enc).as_deref(), Some(&raw[..]), "{enc}");
        }
        // RFC 4648 test vectors.
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32_encode(b"foo"), "MZXW6");
    }

    #[test]
    fn verify_accepts_neighbouring_steps_only() {
        let b32 = base32_encode(RFC_SECRET);
        let now = 59; // counter 1
        assert!(verify_code(&b32, "287082", now));
        // Previous and next step codes also pass (±1 step).
        assert!(verify_code(&b32, "755224", now)); // counter 0
        assert!(verify_code(&b32, "359152", now)); // counter 2
        // Two steps away fails.
        assert!(!verify_code(&b32, "969429", now)); // counter 3
        // Malformed input fails.
        assert!(!verify_code(&b32, "28708", now));
        assert!(!verify_code(&b32, "abcdef", now));
        assert!(!verify_code(&b32, "", now));
    }

    #[test]
    fn recovery_code_hash_ignores_grouping() {
        assert_eq!(
            recovery_code_hash("ABCDE-12345"),
            recovery_code_hash("abcde12345")
        );
        assert_ne!(
            recovery_code_hash("abcde-12345"),
            recovery_code_hash("abcde-12346")
        );
    }
}
