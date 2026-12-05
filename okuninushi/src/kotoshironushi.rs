//! Notification generation and optional mail delivery (see
//! DESIGN.md 5.14).
//!
//! The in-site notification center is the primary channel: events
//! (mentions, assignments, review requests, CI results on one's own
//! PRs, status changes on one's assigned issues) write rows into
//! the notifications table, and the layout badges the header link
//! with the unread count. A user never gets a notification for
//! their own action.
//!
//! Mail is an optional add-on feature (the owner asked for it to
//! exist as a feature, defaulting to off): it sends only when a
//! site admin has configured SMTP on /admin/site *and* the user has
//! saved an address and opted in on /settings. Delivery runs on a
//! spawned thread through the curl subprocess (the same external
//! dependency as webhooks and the holiday fetch — no new crates),
//! and every attempt is recorded in mail_deliveries; a failure is
//! also written to the server log and never affects the action
//! that triggered the notification.

use std::io::Write;
use std::process::{Command, Stdio};

use crate::db::{self, CiPipeline, Issue, PullRequest, User};
use crate::git_ops;
use crate::web;
use crate::AppState;

/// One notification to record (and possibly mail).
pub struct Event {
    pub recipient_id: i64,
    pub actor_id: i64,
    pub kind: &'static str,
    pub project_id: i64,
    pub title: String,
    pub body: String,
    pub url: String,
}

/// Record a notification for `ev.recipient_id` and, when the
/// recipient opted in and SMTP is configured, queue its mail copy.
/// Self-notifications are dropped here so every caller can fire
/// unconditionally.
pub fn notify(state: &AppState, conn: &db::Connection, ev: &Event) {
    if ev.recipient_id <= 0 || ev.recipient_id == ev.actor_id {
        return;
    }
    let _ = db::create_notification(
        conn,
        ev.recipient_id,
        ev.actor_id,
        ev.kind,
        ev.project_id,
        &ev.title,
        &ev.body,
        &ev.url,
    );
    maybe_mail(state, conn, ev);
}

// ---------------------------------------------------------------- mail

/// SMTP settings from the site settings (admin page /admin/site).
/// `None` unless a host is set — mail simply does not exist until
/// an admin configures it.
pub struct SmtpSettings {
    pub host: String,
    pub port: i64,
    pub security: String, // "none" | "starttls" | "tls"
    pub from_addr: String,
    pub username: String,
    pub password: String,
}

pub fn smtp_settings(conn: &db::Connection) -> Option<SmtpSettings> {
    let get = |k: &str| db::site_setting(conn, k).ok().flatten().unwrap_or_default();
    let host = get("smtp_host").trim().to_string();
    if host.is_empty() {
        return None;
    }
    let port: i64 = get("smtp_port").trim().parse().unwrap_or(25);
    let security = match get("smtp_security").as_str() {
        "starttls" => "starttls",
        "tls" => "tls",
        _ => "none",
    }
    .to_string();
    Some(SmtpSettings {
        host,
        port,
        security,
        from_addr: get("smtp_from"),
        username: get("smtp_username"),
        password: get("smtp_password"),
    })
}

fn maybe_mail(state: &AppState, conn: &db::Connection, ev: &Event) {
    let prefs = db::notification_prefs(conn, ev.recipient_id).unwrap_or_default();
    if !prefs.mail_enabled || prefs.email.trim().is_empty() {
        return;
    }
    let Some(settings) = smtp_settings(conn) else {
        return;
    };
    let subject = format!("[Okuninushi] {}", ev.title);
    let body = format!("{}\n\n{}\n", ev.body, ev.url);
    let delivery_id = match db::record_mail_delivery(conn, ev.recipient_id, prefs.email.trim(), &subject) {
        Ok(id) => id,
        Err(_) => return,
    };
    // The send runs off-thread so the triggering action never
    // waits on a mail server; the thread re-locks the DB only to
    // finish the delivery row.
    let db = state.db.clone();
    let to = prefs.email.trim().to_string();
    std::thread::spawn(move || {
        let result = send_mail(&settings, &to, &subject, &body);
        if let Err(e) = &result {
            eprintln!("okuninushi: mail delivery {delivery_id} to {to} failed: {e}");
        }
        if let Ok(conn) = db.lock() {
            let _ = db::finish_mail_delivery(
                &conn,
                delivery_id,
                result.is_ok(),
                result.as_ref().err().map(|s| s.as_str()).unwrap_or(""),
            );
        }
    });
}

/// Minimal base64 (for the RFC 2047 encoded-word subject) — the
/// codebase avoids a base64 dependency elsewhere too.
fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

fn send_mail(settings: &SmtpSettings, to: &str, subject: &str, body: &str) -> Result<(), String> {
    let scheme = if settings.security == "tls" { "smtps" } else { "smtp" };
    let from = if settings.from_addr.trim().is_empty() {
        "okuninushi@localhost"
    } else {
        settings.from_addr.trim()
    };
    let message = format!(
        "From: {}\r\nTo: {}\r\nSubject: =?UTF-8?B?{}?=\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n{}",
        from,
        to,
        base64(subject.as_bytes()),
        body.replace('\n', "\r\n")
    );
    let mut cmd = Command::new("curl");
    cmd.arg("-sS")
        .arg("--max-time")
        .arg("30")
        .arg("--url")
        .arg(format!("{}://{}:{}", scheme, settings.host, settings.port))
        .arg("--mail-from")
        .arg(from)
        .arg("--mail-rcpt")
        .arg(to)
        .arg("--upload-file")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if settings.security == "starttls" {
        cmd.arg("--ssl-reqd");
    }
    if !settings.username.is_empty() {
        cmd.arg("--user").arg(format!("{}:{}", settings.username, settings.password));
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not run curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(message.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("curl failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("curl exited with {}", out.status)
        } else {
            err
        })
    }
}

// ---------------------------------------------------------------- generators

fn excerpt(text: &str, max_chars: usize) -> String {
    let one_line: String = text.chars().take_while(|c| *c != '\n').collect();
    let trimmed = one_line.trim();
    if trimmed.chars().count() > max_chars {
        let cut: String = trimmed.chars().take(max_chars).collect();
        format!("{cut}…")
    } else {
        trimmed.to_string()
    }
}

fn issue_url(conn: &db::Connection, issue: &Issue) -> String {
    db::project_by_id(conn, issue.project_id)
        .ok()
        .flatten()
        .map(|p| format!("/{}/issues/{}", p.key, issue.number))
        .unwrap_or_default()
}

fn pr_url(conn: &db::Connection, pr: &PullRequest) -> String {
    let repo = db::repo_by_id(conn, pr.repository_id).ok().flatten();
    let project = repo
        .as_ref()
        .and_then(|r| db::project_by_id(conn, r.project_id).ok().flatten());
    match (repo, project) {
        (Some(r), Some(p)) => format!("/{}/{}/pulls/{}", p.key, r.name, pr.number),
        _ => String::new(),
    }
}

/// Mentions in an issue comment (or the issue description): every
/// project member whose login is mentioned — with the same
/// code-region and token rules as the dashboard to-dos — gets a
/// notification.
pub fn mentions_issue(state: &AppState, conn: &db::Connection, issue: &Issue, actor: &User, text: &str) {
    let members = db::members_with_ids(conn, issue.project_id).unwrap_or_default();
    for (uid, login, _display, _role) in &members {
        if *uid == actor.id || !web::text_mentions_login(text, login) {
            continue;
        }
        notify(state, conn, &Event {
            recipient_id: *uid,
            actor_id: actor.id,
            kind: "mention",
            project_id: issue.project_id,
            title: format!("#{} {}", issue.number, issue.subject),
            body: format!("{} さんがコメントであなたにメンションしました: {}", actor.display_name, excerpt(text, 120)),
            url: issue_url(conn, issue),
        });
    }
}

/// Mentions in a PR comment (general or line) — same rules as the
/// issue variant.
pub fn mentions_pr(state: &AppState, conn: &db::Connection, pr: &PullRequest, actor: &User, text: &str) {
    let repo = match db::repo_by_id(conn, pr.repository_id) {
        Ok(Some(r)) => r,
        _ => return,
    };
    let members = db::members_with_ids(conn, repo.project_id).unwrap_or_default();
    for (uid, login, _display, _role) in &members {
        if *uid == actor.id || !web::text_mentions_login(text, login) {
            continue;
        }
        notify(state, conn, &Event {
            recipient_id: *uid,
            actor_id: actor.id,
            kind: "mention",
            project_id: repo.project_id,
            title: format!("PR #{} {}", pr.number, pr.title),
            body: format!("{} さんがコメントであなたにメンションしました: {}", actor.display_name, excerpt(text, 120)),
            url: pr_url(conn, pr),
        });
    }
}

/// An issue was created with an assignee (or a template supplied
/// one): tell the assignee.
pub fn issue_created(state: &AppState, conn: &db::Connection, issue: &Issue, actor: &User) {
    if let Some(assignee) = issue.assignee_id {
        notify(state, conn, &Event {
            recipient_id: assignee,
            actor_id: actor.id,
            kind: "assigned",
            project_id: issue.project_id,
            title: format!("#{} {}", issue.number, issue.subject),
            body: format!("{} さんがあなたを担当者に割り当てました", actor.display_name),
            url: issue_url(conn, issue),
        });
    }
    if !issue.description.trim().is_empty() {
        mentions_issue(state, conn, issue, actor, &issue.description);
    }
}

/// Diff-based notifications for an issue edit / kanban move /
/// quick action / automatic transition: a new assignee is told
/// about the assignment; a status change on an issue assigned to
/// someone else is told to that assignee. `before` and `after` are
/// the issue rows around the change.
pub fn issue_changed(
    state: &AppState,
    conn: &db::Connection,
    before: &Issue,
    after: &Issue,
    actor: &User,
) {
    if after.assignee_id != before.assignee_id {
        if let Some(assignee) = after.assignee_id {
            notify(state, conn, &Event {
                recipient_id: assignee,
                actor_id: actor.id,
                kind: "assigned",
                project_id: after.project_id,
                title: format!("#{} {}", after.number, after.subject),
                body: format!("{} さんがあなたを担当者に割り当てました", actor.display_name),
                url: issue_url(conn, after),
            });
        }
        return;
    }
    if after.status_id != before.status_id {
        if let Some(assignee) = after.assignee_id {
            let from = db::status_by_id(conn, before.status_id)
                .ok().flatten().map(|s| s.name).unwrap_or_default();
            let to = db::status_by_id(conn, after.status_id)
                .ok().flatten().map(|s| s.name).unwrap_or_default();
            notify(state, conn, &Event {
                recipient_id: assignee,
                actor_id: actor.id,
                kind: "status",
                project_id: after.project_id,
                title: format!("#{} {}", after.number, after.subject),
                body: format!("{} さんがステータスを変更しました: {} → {}", actor.display_name, from, to),
                url: issue_url(conn, after),
            });
        }
    }
}

/// A reviewer was added to a PR: tell them a review is requested.
pub fn review_requested(
    state: &AppState,
    conn: &db::Connection,
    pr: &PullRequest,
    actor: &User,
    reviewer_id: i64,
) {
    let repo = match db::repo_by_id(conn, pr.repository_id) {
        Ok(Some(r)) => r,
        _ => return,
    };
    notify(state, conn, &Event {
        recipient_id: reviewer_id,
        actor_id: actor.id,
        kind: "review",
        project_id: repo.project_id,
        title: format!("PR #{} {}", pr.number, pr.title),
        body: format!("{} さんがあなたにレビューを依頼しました", actor.display_name),
        url: pr_url(conn, pr),
    });
}

/// A pipeline reached a terminal state: the author of the PR it
/// belongs to (directly, or an open PR whose source tip is the
/// pipeline's commit) hears the outcome. Canceled pipelines are a
/// human decision and stay silent, mirroring the automation hook.
pub fn ci_finished(state: &AppState, conn: &db::Connection, pipeline: &CiPipeline) {
    if !matches!(pipeline.status.as_str(), "success" | "failed" | "error") {
        return;
    }
    let mut prs: Vec<PullRequest> = Vec::new();
    if pipeline.pr_id != 0 {
        if let Ok(Some(pr)) = db::pr_by_id(conn, pipeline.pr_id) {
            prs.push(pr);
        }
    } else if let Ok(Some(repo)) = db::repo_by_id(conn, pipeline.repo_id) {
        let disk = state.config.repos_dir.join(&repo.disk_path);
        for pr in db::list_pull_requests(conn, pipeline.repo_id, Some("open")).unwrap_or_default() {
            if git_ops::branch_tip(&disk, &pr.source_branch).as_deref()
                == Some(pipeline.sha.as_str())
            {
                prs.push(pr);
            }
        }
    }
    let actor = db::user_by_id(conn, pipeline.actor_id).ok().flatten();
    let actor_id = actor.as_ref().map(|u| u.id).unwrap_or(0);
    for pr in &prs {
        notify(state, conn, &Event {
            recipient_id: pr.author_id,
            actor_id,
            kind: "ci",
            project_id: pipeline.project_id,
            title: format!("PR #{} {}", pr.number, pr.title),
            body: format!(
                "CIパイプライン #{} が {} で終了しました",
                pipeline.number,
                pipeline.status
            ),
            url: pr_url(conn, pr),
        });
    }
}
