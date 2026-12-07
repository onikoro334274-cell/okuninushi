//! Display time zone handling.
//!
//! Timestamps are stored as Unix seconds (UTC) everywhere, exactly
//! as before; this module only decides how a timestamp is
//! *rendered* and which calendar date "today" is for a request.
//!
//! Policy (fixed offsets only, documented in README.md):
//! - No tz database and no external crate. A zone is resolved to a
//!   single fixed offset in minutes, plus the label printed after
//!   the time ("JST", "+09:00", "UTC", ...).
//! - A small table maps well-known names such as `Asia/Tokyo` to
//!   their standard-time offset and abbreviation. Regions whose
//!   offset changes with daylight saving time are therefore shown
//!   at their standard-time offset all year; full DST support is
//!   out of scope.
//! - An offset can also be given directly: `+09:00`, `-05:30`,
//!   `+0900` or `+09`. The label is then the normalized offset.
//!
//! Resolution order for a request:
//!   1. the signed-in user's own setting (settings screen, stored
//!      in the `user_timezones` table; empty = no override),
//!   2. the site default from the site settings screen
//!      (`site_settings` key `timezone`, set on `/admin/site`),
//!   3. the site default from the `OKUNINUSHI_TIMEZONE` environment
//!      variable,
//!   4. UTC (the historical behaviour, so an unconfigured site
//!      renders exactly as before).
//!
//! The per-request zone travels in a tokio task-local set by the
//! middleware in main.rs, so the many `fmt_ts` / "today" call sites
//! keep their signatures and automatically render in the zone of
//! the user who asked for the page. Outside a request (background
//! jobs, CLI, unit tests) the site default applies.

use std::future::Future;
use std::sync::RwLock;

/// One resolved display zone: a fixed offset from UTC and the
/// label appended to rendered timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tz {
    pub offset_minutes: i32,
    pub label: String,
    /// The specification this zone was parsed from ("" for UTC
    /// when nothing was configured).
    pub spec: String,
}

impl Tz {
    pub fn utc() -> Tz {
        Tz {
            offset_minutes: 0,
            label: "UTC".to_string(),
            spec: String::new(),
        }
    }

    /// Shift a Unix timestamp into this zone's wall-clock seconds.
    pub fn shift(&self, ts: i64) -> i64 {
        ts + self.offset_minutes as i64 * 60
    }

    /// "YYYY-MM-DD" of a Unix timestamp in this zone.
    pub fn date_string(&self, ts: i64) -> String {
        let (y, m, d) = civil_from_days(self.shift(ts).div_euclid(86_400));
        format!("{y:04}-{m:02}-{d:02}")
    }

    /// Days since the epoch of the calendar date a timestamp
    /// falls on in this zone (the Gantt chart's "today").
    pub fn day_number(&self, ts: i64) -> i64 {
        self.shift(ts).div_euclid(86_400)
    }

    /// Render a Unix timestamp as "YYYY-MM-DD HH:MM <label>".
    pub fn format(&self, ts: i64) -> String {
        let shifted = self.shift(ts);
        let days = shifted.div_euclid(86_400);
        let secs = shifted.rem_euclid(86_400);
        let (y, m, d) = civil_from_days(days);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02} {}",
            y,
            m,
            d,
            secs / 3600,
            (secs % 3600) / 60,
            self.label
        )
    }
}

/// (year, month, day) for days since 1970-01-01
/// (Howard Hinnant's civil-from-days algorithm; the same math the
/// rest of the codebase uses).
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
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

/// Well-known zone names mapped to (fixed offset minutes,
/// abbreviation). These are *standard-time* offsets: daylight
/// saving is not applied (see the module docs).
const NAMED_ZONES: &[(&str, i32, &str)] = &[
    ("UTC", 0, "UTC"),
    ("Etc/UTC", 0, "UTC"),
    ("GMT", 0, "GMT"),
    ("Europe/London", 0, "GMT"),
    ("Europe/Paris", 60, "CET"),
    ("Europe/Berlin", 60, "CET"),
    ("Europe/Moscow", 180, "MSK"),
    ("Asia/Dubai", 240, "GST"),
    ("Asia/Kolkata", 330, "IST"),
    ("Asia/Calcutta", 330, "IST"),
    ("Asia/Bangkok", 420, "ICT"),
    ("Asia/Jakarta", 420, "WIB"),
    ("Asia/Shanghai", 480, "CST"),
    ("Asia/Taipei", 480, "CST"),
    ("Asia/Hong_Kong", 480, "HKT"),
    ("Asia/Singapore", 480, "SGT"),
    ("Asia/Manila", 480, "PHT"),
    ("Australia/Perth", 480, "AWST"),
    ("Asia/Tokyo", 540, "JST"),
    ("Asia/Osaka", 540, "JST"),
    ("Asia/Seoul", 540, "KST"),
    ("Australia/Sydney", 600, "AEST"),
    ("Pacific/Auckland", 720, "NZST"),
    ("Pacific/Honolulu", -600, "HST"),
    ("America/Anchorage", -540, "AKST"),
    ("America/Los_Angeles", -480, "PST"),
    ("America/Denver", -420, "MST"),
    ("America/Chicago", -360, "CST"),
    ("America/New_York", -300, "EST"),
];

/// Parse an offset specification: `+09:00`, `-05:30`, `+0900`,
/// `+09`, optionally prefixed with `UTC` / `GMT`
/// (e.g. `UTC+09:00`). Returns the offset in minutes.
fn parse_offset(spec: &str) -> Option<i32> {
    let s = spec
        .strip_prefix("UTC")
        .or_else(|| spec.strip_prefix("GMT"))
        .unwrap_or(spec);
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1i32, &s[1..]),
        b'-' => (-1i32, &s[1..]),
        _ => return None,
    };
    let (hours, minutes): (i32, i32) = if let Some((h, m)) = rest.split_once(':') {
        if h.is_empty() || h.len() > 2 || m.len() != 2 {
            return None;
        }
        (h.parse().ok()?, m.parse().ok()?)
    } else if rest.len() == 4 && rest.chars().all(|c| c.is_ascii_digit()) {
        (rest[..2].parse().ok()?, rest[2..].parse().ok()?)
    } else if !rest.is_empty() && rest.len() <= 2 && rest.chars().all(|c| c.is_ascii_digit()) {
        (rest.parse().ok()?, 0)
    } else {
        return None;
    };
    if hours > 14 || minutes > 59 || (hours == 14 && minutes != 0) {
        return None;
    }
    Some(sign * (hours * 60 + minutes))
}

fn offset_label(offset_minutes: i32) -> String {
    let sign = if offset_minutes < 0 { "-" } else { "+" };
    let abs = offset_minutes.abs();
    format!("{sign}{:02}:{:02}", abs / 60, abs % 60)
}

/// Parse a zone specification (a well-known name or an offset)
/// into a resolved zone. `None` for anything unrecognized, so a
/// typo falls back instead of breaking rendering.
pub fn parse(spec: &str) -> Option<Tz> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    if spec == "UTC" || spec == "Z" {
        return Some(Tz {
            spec: spec.to_string(),
            ..Tz::utc()
        });
    }
    if let Some((_, offset, label)) = NAMED_ZONES
        .iter()
        .find(|(name, _, _)| name.eq_ignore_ascii_case(spec))
    {
        return Some(Tz {
            offset_minutes: *offset,
            label: label.to_string(),
            spec: spec.to_string(),
        });
    }
    parse_offset(spec).map(|offset| Tz {
        offset_minutes: offset,
        label: if offset == 0 {
            "UTC".to_string()
        } else {
            offset_label(offset)
        },
        spec: spec.to_string(),
    })
}

// ---------- site default ----------

static SITE_DEFAULT: RwLock<Option<Tz>> = RwLock::new(None);

/// Set the site-wide default (called when the server state is
/// built, from the `OKUNINUSHI_TIMEZONE` environment variable).
pub fn set_site_default(tz: Tz) {
    if let Ok(mut slot) = SITE_DEFAULT.write() {
        *slot = Some(tz);
    }
}

/// The site-wide default zone: the configured value, or UTC when
/// nothing was configured (the historical behaviour).
pub fn site_default() -> Tz {
    if let Ok(slot) = SITE_DEFAULT.read() {
        if let Some(tz) = slot.as_ref() {
            return tz.clone();
        }
    }
    Tz::utc()
}

/// The *effective* site default: the site setting `timezone`
/// (saved on the `/admin/site` screen) when it holds a parseable
/// value, else the environment default (`env_default`, normally
/// `Config.site_timezone` from `OKUNINUSHI_TIMEZONE`). A stored
/// value that no longer parses is ignored, never fatal — the
/// admin screen validates on save, so this is only a safety net.
pub fn effective_site_default(conn: &crate::db::Connection, env_default: &Tz) -> Tz {
    match crate::db::site_setting(conn, "timezone") {
        Ok(Some(spec)) => parse(&spec).unwrap_or_else(|| env_default.clone()),
        _ => env_default.clone(),
    }
}

// ---------- per-request zone ----------

tokio::task_local! {
    static CURRENT_TZ: Tz;
}

/// Run `fut` with `tz` as the current display zone.
pub async fn with_tz<Fut>(tz: Tz, fut: Fut) -> Fut::Output
where
    Fut: Future,
{
    CURRENT_TZ.scope(tz, fut).await
}

/// The display zone in effect here: the per-request zone when
/// inside a request, otherwise the site default.
pub fn current_tz() -> Tz {
    CURRENT_TZ
        .try_with(|tz| tz.clone())
        .unwrap_or_else(|_| site_default())
}

/// "YYYY-MM-DD" for today in the current display zone.
pub fn today_string() -> String {
    current_tz().date_string(crate::db::now_unix())
}

/// Days since the epoch for today in the current display zone.
pub fn today_day_number() -> i64 {
    current_tz().day_number(crate::db::now_unix())
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-12-05 01:47 UTC (the field report's example: the issue
    // page showed "2026-12-05 01:47 UTC" where the local time was
    // 10:47 in Japan).
    const KNOWN: i64 = 1_796_435_220;

    #[test]
    fn tokyo_name_resolves_to_plus_nine_jst() {
        let tz = parse("Asia/Tokyo").unwrap();
        assert_eq!(tz.offset_minutes, 540);
        assert_eq!(tz.label, "JST");
        // (a) a known Unix time renders +9h with the JST label.
        assert_eq!(tz.format(KNOWN), "2026-12-05 10:47 JST");
    }

    #[test]
    fn offset_notation_resolves_with_offset_label() {
        let tz = parse("+09:00").unwrap();
        assert_eq!(tz.offset_minutes, 540);
        assert_eq!(tz.label, "+09:00");
        assert_eq!(tz.format(KNOWN), "2026-12-05 10:47 +09:00");
        assert_eq!(parse("+0900").unwrap().offset_minutes, 540);
        assert_eq!(parse("+09").unwrap().offset_minutes, 540);
        assert_eq!(parse("UTC+09:00").unwrap().offset_minutes, 540);
        let west = parse("-05:30").unwrap();
        assert_eq!(west.offset_minutes, -330);
        assert_eq!(west.label, "-05:30");
    }

    #[test]
    fn unset_and_unknown_specs_are_rejected() {
        // (c) nothing configured resolves to plain UTC rendering.
        assert_eq!(Tz::utc().format(KNOWN), "2026-12-05 01:47 UTC");
        assert!(parse("").is_none());
        assert!(parse("   ").is_none());
        assert!(parse("Mars/Olympus").is_none());
        assert!(parse("+15:00").is_none());
        assert!(parse("+09:60").is_none());
        assert!(parse("09:00").is_none());
    }

    #[test]
    fn date_boundary_follows_the_display_zone() {
        // (b) 2026-12-05 00:30 in Japan is still 2026-12-04 in
        // UTC: the date (and therefore the timesheet day column /
        // month, the overdue comparison and the holiday "today")
        // must be the Japanese date for a JST viewer.
        let ts = 1_796_398_200; // 2026-12-04 15:30 UTC = 2026-12-05 00:30 JST
        let jst = parse("Asia/Tokyo").unwrap();
        assert_eq!(jst.date_string(ts), "2026-12-05");
        assert_eq!(&jst.date_string(ts)[..7], "2026-12");
        assert_eq!(Tz::utc().date_string(ts), "2026-12-04");
        // The same instant at the year boundary: JST is already
        // in the new year while UTC is not.
        let new_year = 1_767_195_000; // 2025-12-31 15:30 UTC = 2026-01-01 00:30 JST
        assert_eq!(jst.date_string(new_year), "2026-01-01");
        assert_eq!(Tz::utc().date_string(new_year), "2025-12-31");
        // Day numbers (Gantt "today") shift with the zone too.
        assert_eq!(jst.day_number(ts), Tz::utc().day_number(ts) + 1);
    }

    #[test]
    fn named_zones_are_fixed_offsets() {
        // Daylight-saving regions resolve to their standard-time
        // offset; that limitation is documented, not hidden.
        assert_eq!(parse("America/New_York").unwrap().offset_minutes, -300);
        assert_eq!(parse("Europe/Paris").unwrap().offset_minutes, 60);
        assert_eq!(parse("asia/tokyo").unwrap().offset_minutes, 540);
    }
}
