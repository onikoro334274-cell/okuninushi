//! Cron expressions for CI pipeline schedules (DESIGN.md 5.44).
//!
//! A deliberately small dialect of the standard 5-field cron
//! format — `minute hour day-of-month month day-of-week` — where
//! each field accepts `*`, a single value, a range `a-b`, a step
//! `*/n` or `a-b/n`, and comma-separated lists of those. Names
//! (JAN, MON) are not supported; day-of-week is 0-7 with both 0
//! and 7 meaning Sunday.
//!
//! The day-of-month / day-of-week interaction follows Vixie cron:
//! when BOTH fields are restricted (neither is `*`), a day matches
//! when EITHER field matches; otherwise both must match.
//!
//! Times are interpreted as wall-clock in a fixed UTC offset (the
//! site time zone — `tz::Tz` is a fixed-offset model with no DST),
//! so "next run" is computed by stepping minute by minute through
//! shifted wall-clock seconds. The search horizon is two years,
//! which covers even Feb-29-only schedules.

/// A parsed cron expression: for each field, the set of matching
/// values as a bitmask-friendly sorted vector, plus whether the
/// day-of-month / day-of-week fields were written as `*`.
#[derive(Debug, Clone, PartialEq)]
pub struct CronExpr {
    minutes: Vec<i64>,
    hours: Vec<i64>,
    dom: Vec<i64>,
    months: Vec<i64>,
    dow: Vec<i64>,
    dom_star: bool,
    dow_star: bool,
}

fn parse_field(text: &str, min: i64, max: i64, what: &str) -> Result<Vec<i64>, String> {
    if text.is_empty() {
        return Err(format!("empty {what} field"));
    }
    let mut values: Vec<i64> = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("empty item in {what} field '{text}'"));
        }
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step: i64 = s
                    .parse()
                    .map_err(|_| format!("invalid step in {what} field '{part}'"))?;
                if step < 1 {
                    return Err(format!("step must be at least 1 in {what} field '{part}'"));
                }
                (r, step)
            }
            None => (part, 1),
        };
        let (lo, hi) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let a: i64 = a
                .parse()
                .map_err(|_| format!("invalid range start in {what} field '{part}'"))?;
            let b: i64 = b
                .parse()
                .map_err(|_| format!("invalid range end in {what} field '{part}'"))?;
            if a > b {
                return Err(format!("range start exceeds range end in {what} field '{part}'"));
            }
            (a, b)
        } else {
            let v: i64 = range_part
                .parse()
                .map_err(|_| format!("invalid value in {what} field '{part}'"))?;
            // A lone value with a step (`5/10`) means "from 5 to
            // the field max, every 10" in Vixie cron.
            if part.contains('/') {
                (v, max)
            } else {
                (v, v)
            }
        };
        if lo < min || hi > max {
            return Err(format!(
                "{what} value out of range ({min}-{max}) in '{part}'"
            ));
        }
        let mut v = lo;
        while v <= hi {
            if !values.contains(&v) {
                values.push(v);
            }
            v += step;
        }
    }
    values.sort_unstable();
    Ok(values)
}

impl CronExpr {
    pub fn parse(text: &str) -> Result<CronExpr, String> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "a cron expression needs exactly 5 fields \
                 (minute hour day-of-month month day-of-week), got {}",
                fields.len()
            ));
        }
        let minutes = parse_field(fields[0], 0, 59, "minute")?;
        let hours = parse_field(fields[1], 0, 23, "hour")?;
        let dom = parse_field(fields[2], 1, 31, "day-of-month")?;
        let months = parse_field(fields[3], 1, 12, "month")?;
        // Day-of-week accepts 0-7; 7 is folded onto 0 (Sunday).
        let mut dow = parse_field(fields[4], 0, 7, "day-of-week")?;
        if dow.contains(&7) {
            dow.retain(|v| *v != 7);
            if !dow.contains(&0) {
                dow.push(0);
                dow.sort_unstable();
            }
        }
        Ok(CronExpr {
            minutes,
            hours,
            dom,
            months,
            dow,
            dom_star: fields[2] == "*",
            dow_star: fields[4] == "*",
        })
    }

    fn day_matches(&self, days_since_epoch: i64) -> bool {
        let (_, month, dom) = crate::tz::civil_from_days(days_since_epoch);
        if !self.months.contains(&month) {
            return false;
        }
        // 1970-01-01 was a Thursday; with 0 = Sunday the weekday
        // of a day number is (days + 4) mod 7.
        let dow = (days_since_epoch + 4).rem_euclid(7);
        let dom_hit = self.dom.contains(&dom);
        let dow_hit = self.dow.contains(&dow);
        if !self.dom_star && !self.dow_star {
            // Both restricted: Vixie cron matches on EITHER.
            dom_hit || dow_hit
        } else {
            dom_hit && dow_hit
        }
    }

    /// The first run time strictly after `after_unix`, with the
    /// expression read as wall-clock in a zone `offset_minutes`
    /// ahead of UTC. None when nothing matches within two years.
    pub fn next_after(&self, after_unix: i64, offset_minutes: i32) -> Option<i64> {
        let offset = offset_minutes as i64 * 60;
        // Start at the first whole minute after `after_unix`.
        let mut t = (after_unix.div_euclid(60) + 1) * 60;
        let horizon = t + 2 * 366 * 86_400;
        while t <= horizon {
            let wall = t + offset;
            let days = wall.div_euclid(86_400);
            let secs = wall.rem_euclid(86_400);
            if self.day_matches(days) {
                let hour = secs / 3600;
                let minute = (secs % 3600) / 60;
                if self.hours.contains(&hour) && self.minutes.contains(&minute) {
                    return Some(t);
                }
                t += 60;
            } else {
                // Skip to the next wall-clock midnight.
                t += 86_400 - secs;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(y: i64, mo: i64, d: i64, h: i64, mi: i64) -> i64 {
        // Days from civil (Howard Hinnant's algorithm, inverse of
        // tz::civil_from_days).
        let y_adj = if mo <= 2 { y - 1 } else { y };
        let era = y_adj.div_euclid(400);
        let yoe = y_adj - era * 400;
        let mp = if mo > 2 { mo - 3 } else { mo + 9 };
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        days * 86_400 + h * 3600 + mi * 60
    }

    #[test]
    fn timestamp_helper_matches_known_epoch() {
        assert_eq!(ts(1970, 1, 1, 0, 0), 0);
        // 2026-12-08 is a Tuesday.
        assert_eq!(ts(2026, 12, 8, 0, 0), 1_796_688_000);
    }

    #[test]
    fn every_minute() {
        let c = CronExpr::parse("* * * * *").unwrap();
        assert_eq!(c.next_after(ts(2026, 12, 8, 10, 0), 0), Some(ts(2026, 12, 8, 10, 1)));
        // Strictly after: an exact hit rolls to the next minute.
        assert_eq!(c.next_after(ts(2026, 12, 8, 10, 1), 0), Some(ts(2026, 12, 8, 10, 2)));
    }

    #[test]
    fn daily_at_9_jst() {
        let c = CronExpr::parse("0 9 * * *").unwrap();
        // 2026-12-08 00:30 UTC = 09:30 JST: today's 09:00 JST has
        // passed, so the next run is tomorrow 09:00 JST = 00:00 UTC.
        assert_eq!(
            c.next_after(ts(2026, 12, 8, 0, 30), 540),
            Some(ts(2026, 12, 9, 0, 0))
        );
        // 2026-12-07 23:00 UTC = 2026-12-08 08:00 JST: next is
        // 09:00 JST today = 00:00 UTC.
        assert_eq!(
            c.next_after(ts(2026, 12, 7, 23, 0), 540),
            Some(ts(2026, 12, 8, 0, 0))
        );
    }

    #[test]
    fn step_and_range_fields() {
        let c = CronExpr::parse("*/15 9-17 * * *").unwrap();
        assert_eq!(c.next_after(ts(2026, 12, 8, 9, 7), 0), Some(ts(2026, 12, 8, 9, 15)));
        assert_eq!(c.next_after(ts(2026, 12, 8, 17, 45), 0), Some(ts(2026, 12, 9, 9, 0)));
        let c = CronExpr::parse("0 9,18 * * *").unwrap();
        assert_eq!(c.next_after(ts(2026, 12, 8, 10, 0), 0), Some(ts(2026, 12, 8, 18, 0)));
    }

    #[test]
    fn weekly_and_sunday_aliases() {
        // 2026-12-08 is a Tuesday. Mondays at 10:00: next is 12-14.
        let c = CronExpr::parse("0 10 * * 1").unwrap();
        assert_eq!(c.next_after(ts(2026, 12, 8, 0, 0), 0), Some(ts(2026, 12, 14, 10, 0)));
        // Sunday as 0 and as 7 agree: next Sunday is 2026-12-13.
        for expr in ["0 12 * * 0", "0 12 * * 7"] {
            let c = CronExpr::parse(expr).unwrap();
            assert_eq!(
                c.next_after(ts(2026, 12, 8, 0, 0), 0),
                Some(ts(2026, 12, 13, 12, 0)),
                "{expr}"
            );
        }
    }

    #[test]
    fn dom_dow_or_rule() {
        // The 15th OR any Friday. 2026-12-08 (Tue) -> Friday 12-11
        // comes before the 15th.
        let c = CronExpr::parse("0 0 15 * 5").unwrap();
        assert_eq!(c.next_after(ts(2026, 12, 8, 0, 0), 0), Some(ts(2026, 12, 11, 0, 0)));
        // With dow unrestricted, only the 15th counts.
        let c = CronExpr::parse("0 0 15 * *").unwrap();
        assert_eq!(c.next_after(ts(2026, 12, 8, 0, 0), 0), Some(ts(2026, 12, 15, 0, 0)));
        // Monthly on the 1st.
        let c = CronExpr::parse("30 4 1 * *").unwrap();
        assert_eq!(c.next_after(ts(2026, 12, 8, 0, 0), 0), Some(ts(2027, 1, 1, 4, 30)));
    }

    #[test]
    fn leap_day_schedule() {
        let c = CronExpr::parse("0 0 29 2 *").unwrap();
        assert_eq!(c.next_after(ts(2026, 12, 8, 0, 0), 0), Some(ts(2028, 2, 29, 0, 0)));
    }

    #[test]
    fn invalid_expressions() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-2 * * * *",
            "x * * * *",
            "1,,2 * * * *",
            "JAN * * * *",
        ] {
            assert!(CronExpr::parse(bad).is_err(), "{bad:?} must be rejected");
        }
    }
}
