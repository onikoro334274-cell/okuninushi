//! Gantt chart UI (DESIGN.md section 5.2).
//!
//! Server-side rendered bars (plain HTML/CSS, no heavy JS): one row
//! per issue, positioned by start/due date inside a window that is
//! derived from the issues themselves and can be shifted by month.
//! Parent issues get a summary bar spanning their visible
//! descendants; progress is the `done_ratio` fill inside each bar.
//! Issues without any usable date (their own or a descendant's) are
//! listed under the chart instead of being dropped silently.

use kunitokotachi::{Request, Response};
use std::collections::{HashMap, HashSet};

use crate::futsunushi;
use crate::db::{self, Issue, IssueFilter, IssueStatus, Project, Tracker, User};
use crate::i18n;
use crate::web::{self, esc};
use crate::AppState;

// ---------- civil date math (days since 1970-01-01) ----------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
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

fn days_in_month(y: i64, m: i64) -> i64 {
    let (ny, nm) = add_months(y, m, 1);
    days_from_civil(ny, nm, 1) - days_from_civil(y, m, 1)
}

fn add_months(y: i64, m: i64, delta: i64) -> (i64, i64) {
    let total = y * 12 + (m - 1) + delta;
    (total.div_euclid(12), total.rem_euclid(12) + 1)
}

/// "YYYY-MM-DD" -> days since epoch; None for malformed input.
fn parse_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if s.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

fn fmt_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn today_days() -> i64 {
    // Today in the current display time zone,
    // as a day number in the same scale as parse_date.
    crate::tz::today_day_number()
}

// ---------- styles ----------

// Chart styles (.gt-*) live in the shared external stylesheet
// (/assets/app.css, assets.rs) — no <style> block here. Only the
// data-driven geometry (bar positions/widths) stays inline.

// ---------- data preparation ----------

struct Row {
    issue: Issue,
    depth: usize,
    /// Effective (start, due) in days; None -> no bar (listed below).
    range: Option<(i64, i64)>,
    is_parent: bool,
}

/// The issue's own range: a single date is used for both ends.
fn own_range(i: &Issue) -> Option<(i64, i64)> {
    let s = i.start_date.as_deref().and_then(parse_date);
    let d = i.due_date.as_deref().and_then(parse_date);
    match (s, d) {
        (Some(a), Some(b)) => Some((a.min(b), a.max(b))),
        (Some(a), None) => Some((a, a)),
        (None, Some(b)) => Some((b, b)),
        (None, None) => None,
    }
}

/// Effective range: own dates widened to cover all visible
/// descendants (so a parent bar spans its children).
fn eff_range(
    issue: &Issue,
    children: &HashMap<i64, Vec<i64>>,
    by_id: &HashMap<i64, Issue>,
    memo: &mut HashMap<i64, Option<(i64, i64)>>,
    visiting: &mut HashSet<i64>,
) -> Option<(i64, i64)> {
    if let Some(v) = memo.get(&issue.id) {
        return *v;
    }
    if !visiting.insert(issue.id) {
        return own_range(issue); // defensive: break parent cycles
    }
    let mut range = own_range(issue);
    if let Some(kids) = children.get(&issue.id).cloned() {
        for kid_id in kids {
            if let Some(kid) = by_id.get(&kid_id) {
                if let Some((ks, kd)) = eff_range(kid, children, by_id, memo, visiting) {
                    range = Some(match range {
                        None => (ks, kd),
                        Some((s, d)) => (s.min(ks), d.max(kd)),
                    });
                }
            }
        }
    }
    visiting.remove(&issue.id);
    memo.insert(issue.id, range);
    range
}

/// Flatten the visible issues into display order (parents before
/// children, siblings by start date then number).
fn build_rows(issues: &[Issue]) -> Vec<Row> {
    let by_id: HashMap<i64, Issue> = issues.iter().map(|i| (i.id, i.clone())).collect();
    let visible: HashSet<i64> = by_id.keys().cloned().collect();
    let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut roots: Vec<Issue> = Vec::new();
    for i in issues {
        match i.parent_issue_id {
            Some(pid) if visible.contains(&pid) && pid != i.id => {
                children.entry(pid).or_default().push(i.id);
            }
            _ => roots.push(i.clone()),
        }
    }
    let mut memo: HashMap<i64, Option<(i64, i64)>> = HashMap::new();
    for r in &roots {
        eff_range(r, &children, &by_id, &mut memo, &mut HashSet::new());
    }
    let start_of = |memo: &HashMap<i64, Option<(i64, i64)>>, id: i64| {
        memo.get(&id).copied().flatten().map(|(s, _)| s)
    };
    roots.sort_by_key(|i| (start_of(&memo, i.id), i.number));
    let mut rows = Vec::new();
    fn walk(
        issue: &Issue,
        depth: usize,
        children: &HashMap<i64, Vec<i64>>,
        by_id: &HashMap<i64, Issue>,
        memo: &mut HashMap<i64, Option<(i64, i64)>>,
        rows: &mut Vec<Row>,
    ) {
        let range = eff_range(issue, children, by_id, memo, &mut HashSet::new());
        rows.push(Row {
            issue: issue.clone(),
            depth,
            range,
            is_parent: children.contains_key(&issue.id),
        });
        let mut kids: Vec<Issue> = children
            .get(&issue.id)
            .map(|ids| ids.iter().filter_map(|id| by_id.get(id).cloned()).collect())
            .unwrap_or_default();
        kids.sort_by_key(|k| {
            (
                memo.get(&k.id).copied().flatten().map(|(s, _)| s),
                k.number,
            )
        });
        for kid in &kids {
            walk(kid, depth + 1, children, by_id, memo, rows);
        }
    }
    for r in &roots {
        walk(r, 0, &children, &by_id, &mut memo, &mut rows);
    }
    rows
}

// ---------- display window ----------

struct Window {
    start: i64, // days; always the first day of a month
    days: i64,
    months: i64,
    explicit: bool,
}

fn resolve_window(req: &Request, rows: &[Row], today: i64) -> Window {
    let from = req.query_get("from").and_then(|v| parse_date(v)).map(|d| {
        let (y, m, _) = civil_from_days(d);
        days_from_civil(y, m, 1)
    });
    let months = req
        .query_get("months")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|m| (1..=12).contains(m));
    if let (Some(start), Some(months)) = (from, months) {
        let (y, m, _) = civil_from_days(start);
        let (ey, em) = add_months(y, m, months);
        return Window {
            start,
            days: days_from_civil(ey, em, 1) - start,
            months,
            explicit: true,
        };
    }
    // Auto: cover every bar and today, snapped to whole months,
    // capped at 12 months from the start.
    let mut lo = today;
    let mut hi = today;
    for r in rows {
        if let Some((s, d)) = r.range {
            lo = lo.min(s);
            hi = hi.max(d);
        }
    }
    let (sy, sm, _) = civil_from_days(lo);
    let start = days_from_civil(sy, sm, 1);
    let (hy, hm, _) = civil_from_days(hi);
    let mut months = (hy * 12 + hm) - (sy * 12 + sm) + 1;
    months = months.clamp(1, 12);
    let (ey, em) = add_months(sy, sm, months);
    Window {
        start,
        days: days_from_civil(ey, em, 1) - start,
        months,
        explicit: false,
    }
}

fn day_px(days: i64) -> i64 {
    match days {
        0..=31 => 20,
        32..=62 => 14,
        63..=93 => 10,
        94..=186 => 6,
        187..=372 => 4,
        _ => 3,
    }
}

// ---------- query strings (filters are carried across nav links) ----------

fn filter_params(filter: &IssueFilter) -> Vec<(String, String)> {
    let mut v = Vec::new();
    for x in &filter.status_ids {
        v.push(("status".into(), x.to_string()));
    }
    for x in &filter.tracker_ids {
        v.push(("tracker".into(), x.to_string()));
    }
    for x in &filter.assignee_ids {
        v.push(("assignee".into(), x.to_string()));
    }
    for x in &filter.priorities {
        v.push(("priority".into(), x.to_string()));
    }
    v
}

/// Parse repeated parameter values into ids, dropping values
/// that are not numbers and duplicates (order is preserved).
fn parse_id_list<'a>(values: impl Iterator<Item = &'a str>) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    for v in values {
        if let Ok(id) = v.parse::<i64>() {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// Visible row count of a multi-select filter control.
fn multi_size(count: usize) -> usize {
    count.clamp(2, 6)
}

fn query_string(params: &[(String, String)]) -> String {
    if params.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = params
            .iter()
            .map(|(k, v)| format!("{}={}", web::url_encode(k, false), web::url_encode(v, false)))
            .collect();
        format!("?{}", parts.join("&"))
    }
}

// ---------- page ----------

struct Ctx {
    user: User,
    project: Project,
    role: String,
    csrf: String,
}

fn load(state: &AppState, req: &Request) -> Result<Ctx, Response> {
    let user = web::require_user(state, &req.headers)?;
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = web::load_project_for(state, &user, &key).ok_or_else(web::not_found)?;
    Ok(Ctx {
        user,
        project,
        role,
        csrf: futsunushi::csrf_token(&req.headers),
    })
}

fn filter_form(
    lang: &str,
    key: &str,
    filter: &IssueFilter,
    statuses: &[IssueStatus],
    trackers: &[Tracker],
    members: &[(i64, String, String, String)],
    window: &Window,
) -> String {
    let opts = |current: &[i64], items: &[(i64, String)]| -> String {
        let mut out = String::new();
        for (id, name) in items {
            let sel = if current.contains(id) { " selected" } else { "" };
            out.push_str(&format!("<option value=\"{id}\"{sel}>{}</option>", esc(name)));
        }
        out
    };
    let status_items: Vec<(i64, String)> = statuses.iter().map(|s| (s.id, s.name.clone())).collect();
    let tracker_items: Vec<(i64, String)> = trackers.iter().map(|t| (t.id, t.name.clone())).collect();
    let member_items: Vec<(i64, String)> = members
        .iter()
        .map(|(uid, login, display, _)| (*uid, format!("{display} ({login})")))
        .collect();
    let priority_items: Vec<(i64, String)> = (1..=4).map(|p| (p, i18n::priority(lang, p))).collect();
    let hidden = if window.explicit {
        format!(
            "<input type=\"hidden\" name=\"from\" value=\"{}\">\
             <input type=\"hidden\" name=\"months\" value=\"{}\">",
            fmt_date(window.start),
            window.months
        )
    } else {
        String::new()
    };
    format!(
        "<form method=\"get\" action=\"/{key}/gantt\" class=\"filters\">{hidden}\
         <label>{} <select name=\"status\" multiple size=\"{}\">{}</select></label> \
         <label>{} <select name=\"assignee\" multiple size=\"{}\">{}</select></label> \
         <label>{} <select name=\"tracker\" multiple size=\"{}\">{}</select></label> \
         <label>{} <select name=\"priority\" multiple size=\"4\">{}</select></label> \
         <button type=\"submit\">{}</button></form>",
        i18n::t(lang, "common.status"),
        multi_size(status_items.len()),
        opts(&filter.status_ids, &status_items),
        i18n::t(lang, "common.assignee"),
        multi_size(member_items.len()),
        opts(&filter.assignee_ids, &member_items),
        i18n::t(lang, "common.tracker"),
        multi_size(tracker_items.len()),
        opts(&filter.tracker_ids, &tracker_items),
        i18n::t(lang, "common.priority"),
        opts(&filter.priorities, &priority_items),
        i18n::t(lang, "common.filter"),
    )
}

pub async fn gantt_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let filter = IssueFilter {
        status_ids: parse_id_list(req.query_all("status").into_iter()),
        tracker_ids: parse_id_list(req.query_all("tracker").into_iter()),
        assignee_ids: parse_id_list(req.query_all("assignee").into_iter()),
        priorities: parse_id_list(req.query_all("priority").into_iter()),
    };
    let (issues, statuses, trackers, members) = {
        let conn = state.db.lock().unwrap();
        (
            db::list_issues(&conn, ctx.project.id, &filter).unwrap_or_default(),
            db::list_statuses(&conn).unwrap_or_default(),
            db::list_trackers(&conn).unwrap_or_default(),
            db::members_with_ids(&conn, ctx.project.id).unwrap_or_default(),
        )
    };
    let status_of = |id: i64| statuses.iter().find(|s| s.id == id);
    let today = today_days();
    let rows = build_rows(&issues);
    let window = resolve_window(&req, &rows, today);
    let px = day_px(window.days);
    let chart_w = window.days * px;
    let key = ctx.project.key.clone();

    // ----- period navigation (filters carried over) -----
    let (wy, wm, _) = civil_from_days(window.start);
    let (py, pm) = add_months(wy, wm, -1);
    let (ny, nm) = add_months(wy, wm, 1);
    let base = filter_params(&filter);
    let shifted = |y: i64, m: i64| {
        let mut p = base.clone();
        p.push(("from".into(), fmt_date(days_from_civil(y, m, 1))));
        p.push(("months".into(), window.months.to_string()));
        query_string(&p)
    };
    let nav = format!(
        "<p class=\"gt-nav\"><a href=\"/{key}/gantt{}\">&larr; {}</a> · \
         <a href=\"/{key}/gantt{}\">{}</a> · \
         <a href=\"/{key}/gantt{}\">{} &rarr;</a></p>",
        shifted(py, pm),
        i18n::t(&lang, "gantt.prev_month"),
        query_string(&base),
        i18n::t(&lang, "gantt.today"),
        shifted(ny, nm),
        i18n::t(&lang, "gantt.next_month"),
    );

    // ----- scale header (months, then Monday-aligned week ticks) -----
    let mut months_html = String::new();
    {
        let mut cur = window.start;
        let end = window.start + window.days;
        while cur < end {
            let (y, m, _) = civil_from_days(cur);
            let seg_end = (cur + days_in_month(y, m)).min(end);
            let name = i18n::t(&lang, &format!("gantt.month.{m}"));
            let label = i18n::tf(
                &lang,
                "gantt.month_label",
                &[("month", &name), ("year", &y.to_string())],
            );
            months_html.push_str(&format!(
                "<div class=\"gt-month\" style=\"left:{}px;width:{}px\">{}</div>",
                (cur - window.start) * px,
                (seg_end - cur) * px,
                esc(&label)
            ));
            cur = seg_end;
        }
    }
    let mut weeks_html = String::new();
    {
        // Day 0 (1970-01-01) was a Thursday, so Mondays satisfy
        // (d + 4) % 7 == 1. Cells run from the window start and from
        // each Monday inside the window.
        let end = window.start + window.days;
        let mut bounds: Vec<i64> = vec![window.start];
        let mut d = window.start + 1;
        while d < end {
            if (d + 4).rem_euclid(7) == 1 {
                bounds.push(d);
            }
            d += 1;
        }
        bounds.push(end);
        for pair in bounds.windows(2) {
            let (s, e) = (pair[0], pair[1]);
            let (_, _, dom) = civil_from_days(s);
            weeks_html.push_str(&format!(
                "<div class=\"gt-week\" style=\"left:{}px;width:{}px\">{}</div>",
                (s - window.start) * px,
                (e - s) * px,
                dom
            ));
        }
    }
    let today_in = today >= window.start && today < window.start + window.days;
    let today_div = if today_in {
        format!(
            "<div class=\"gt-today\" style=\"left:{}px\"></div>",
            (today - window.start) * px + px / 2 - 1
        )
    } else {
        String::new()
    };
    let header = format!(
        "<div class=\"gt-row gt-head\"><div class=\"gt-label\">{}</div>\
         <div class=\"gt-chart\" style=\"width:{chart_w}px\">\
         <div class=\"gt-months\">{months_html}</div>\
         <div class=\"gt-weeks\">{weeks_html}</div>{today_div}</div></div>",
        i18n::t(&lang, "gantt.col.issue"),
    );

    // ----- issue rows -----
    let mut rows_html = String::new();
    let mut no_date: Vec<&Row> = Vec::new();
    for row in &rows {
        let i = &row.issue;
        let closed = status_of(i.status_id).map(|s| s.is_closed).unwrap_or(false);
        let overdue = !closed
            && i.due_date
                .as_deref()
                .and_then(parse_date)
                .map(|d| d < today)
                .unwrap_or(false);
        let subject = format!("#{} {}", i.number, esc(&i.subject));
        let subject_html = if overdue {
            format!("<span class=\"err\">{subject}</span>")
        } else {
            subject
        };
        let bar = match row.range {
            Some((s, d)) => {
                let left = ((s - window.start) * px).max(0);
                let right = ((d + 1 - window.start) * px).min(chart_w);
                let w = (right - left).max(px / 2);
                let mut cls = String::from("gt-bar");
                if row.is_parent {
                    cls.push_str(" gt-parent");
                }
                if closed {
                    cls.push_str(" gt-closed");
                }
                if overdue {
                    cls.push_str(" gt-over");
                }
                let title = i18n::tf(
                    &lang,
                    "gantt.bar_title",
                    &[
                        ("start", &fmt_date(s)),
                        ("due", &fmt_date(d)),
                        ("ratio", &i.done_ratio.to_string()),
                    ],
                );
                format!(
                    "<div class=\"{cls}\" style=\"left:{left}px;width:{w}px\" title=\"{}\">\
                     <div class=\"gt-fill\" style=\"width:{}%\"></div></div>",
                    esc(&title),
                    i.done_ratio.clamp(0, 100)
                )
            }
            None => {
                no_date.push(row);
                String::new()
            }
        };
        rows_html.push_str(&format!(
            "<div class=\"gt-row\"><div class=\"gt-label\" style=\"padding-left:{}px\">\
             <a href=\"/{key}/issues/{}\">{}</a> <span class=\"gt-meta\">{}</span></div>\
             <div class=\"gt-chart\" style=\"width:{chart_w}px\">{today_div}{bar}</div></div>",
            8 + row.depth * 18,
            i.number,
            subject_html,
            esc(status_of(i.status_id).map(|s| s.name.as_str()).unwrap_or("")),
        ));
    }

    let chart = if rows.is_empty() {
        format!("<div class=\"blankslate\"><p>{}</p></div>", i18n::t(&lang, "gantt.empty"))
    } else {
        format!(
            "<div class=\"gt-wrap\"><div style=\"width:{}px\">{header}{rows_html}</div></div>",
            280 + chart_w + 2,
        )
    };

    let no_date_html = if no_date.is_empty() {
        String::new()
    } else {
        let mut items = String::new();
        for row in &no_date {
            let i = &row.issue;
            items.push_str(&format!(
                "<li style=\"padding-left:{}px\"><a href=\"/{key}/issues/{}\">#{}</a> {}</li>",
                row.depth * 18,
                i.number,
                i.number,
                esc(&i.subject)
            ));
        }
        format!(
            "<h2>{}</h2><ul>{items}</ul>",
            esc(&i18n::tf(
                &lang,
                "gantt.no_dates",
                &[("count", &no_date.len().to_string())]
            )),
        )
    };

    let filter_html = filter_form(&lang, &key, &filter, &statuses, &trackers, &members, &window);
    let crumbs = crate::web::project_crumbs(
        &lang,
        &ctx.project,
        vec![(
            i18n::t(&lang, "gantt.title"),
            format!("/{}/gantt", ctx.project.key),
        )],
    );
    let sidebar = crate::web::project_sidebar(&state, &lang, &ctx.project, &ctx.role, "gantt");
    let body = format!(
        "{crumbs}<h1>{}</h1>\
         {filter_html}{nav}{chart}{no_date_html}",
        esc(&i18n::tf(
            &lang,
            "gantt.heading",
            &[("project", &esc(&ctx.project.name))]
        )),
        crumbs = crumbs,
    );
    let title = i18n::t(&lang, "gantt.title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}
