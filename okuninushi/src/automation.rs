//! Automation layer: OneDev-style issue
//! state auto-transition rules and the CI-failure auto-issue.
//!
//! Rules are project-scoped rows (issue_transition_rules) with a
//! trigger (`pr_merged` / `ci_success`), an optional From status
//! (0 = any), a To status, and an optional branch condition. They
//! fire on top of — never instead of — the older fixed mechanisms,
//! in this documented order:
//!
//!   1. push scan: `Refs #n` links, `Closes #n` moves
//!      the issue to the closed status, `@time` records work;
//!   2. PR-merge rules (this module), when a merge completes;
//!   3. CI-success rules (this module), when a pipeline succeeds.
//!
//! Quick actions are a human's explicit commands and are
//! independent of this ordering. A rule sees the issue's status as
//! left by the previous steps and by earlier rules (rules apply in
//! registration order), so an admin constrains a rule's reach with
//! its From status. Every application is journaled as an automatic
//! transition with the acting user (the merger / the pipeline's
//! actor) as the journal author.
//!
//! The CI-failure auto-issue (OneDev's post-build CreateIssueAction,
//! minimal form) creates at most one issue per pipeline: the
//! ci_failure_issues marker row is checked and written under the
//! same DB-lock hold as the issue creation.

use crate::db::{self, CiPipeline, PullRequest, User};
use crate::git_ops;
use crate::AppState;

/// Apply the rules of one trigger to a set of issues. `branch` is
/// the branch the trigger is about (a PR's target branch, or a
/// pipeline's ref). Issues are processed in id order, rules in
/// registration order; each applied rule is journaled.
fn apply_rules(
    state: &AppState,
    project_id: i64,
    trigger: &str,
    branch: &str,
    issue_ids: &[i64],
    actor: &User,
    trigger_note: &str,
) {
    let conn = match state.db.lock() {
        Ok(c) => c,
        Err(_) => return,
    };
    let rules = db::list_transition_rules(&conn, project_id).unwrap_or_default();
    let rules: Vec<_> = rules
        .iter()
        .filter(|r| {
            r.trigger_kind == trigger
                && (r.branch.is_empty() || r.branch == branch)
        })
        .collect();
    if rules.is_empty() {
        return;
    }
    let mut ids: Vec<i64> = issue_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    for issue_id in ids {
        for rule in &rules {
            // Re-read per rule: an earlier rule may have moved the
            // issue, and the next rule's From must see that.
            let issue = match db::issue_by_id(&conn, issue_id) {
                Ok(Some(i)) if i.project_id == project_id => i,
                _ => continue,
            };
            if rule.from_status_id != 0 && rule.from_status_id != issue.status_id {
                continue;
            }
            if issue.status_id == rule.to_status_id {
                continue;
            }
            let from_name = db::status_by_id(&conn, issue.status_id)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_default();
            let to_name = db::status_by_id(&conn, rule.to_status_id)
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_default();
            if db::set_issue_status(&conn, issue.id, rule.to_status_id).is_ok() {
                let _ = db::add_journal(
                    &conn,
                    issue.id,
                    actor.id,
                    Some(&format!(
                        "自動遷移ルールにより「{}」へ変更（{}）",
                        to_name, trigger_note
                    )),
                    &format!("ステータス: {} → {}", from_name, to_name),
                );
                // Notifications: an automatic transition
                // is a status change like any other for the
                // assignee.
                let mut after = issue.clone();
                after.status_id = rule.to_status_id;
                crate::kotoshironushi::issue_changed(state, &conn, &issue, &after, actor);
            }
        }
    }
}

/// PR-merge trigger: the issues linked to the PR (from `Refs #n` /
/// `Closes #n` in its title/body) are the rule targets; the branch
/// condition matches the PR's target branch. Called next to
/// `hayatama::on_merge_completed` in every merge path.
pub fn on_pr_merged(state: &AppState, pr: &PullRequest, actor: &User) {
    let (project_id, issue_ids) = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        let repo = match db::repo_by_id(&conn, pr.repository_id) {
            Ok(Some(r)) => r,
            _ => return,
        };
        let issues = db::issues_for_pr(&conn, pr.id).unwrap_or_default();
        (repo.project_id, issues.iter().map(|i| i.id).collect::<Vec<_>>())
    };
    apply_rules(
        state,
        project_id,
        "pr_merged",
        &pr.target_branch,
        &issue_ids,
        actor,
        &format!("PR #{} のマージ", pr.number),
    );
    // Webhook fan-out for the merge itself lives with the other
    // pull.merged emit sites; this hook is rules-only.
}

/// Pipeline-terminal hook, called from `hayatama::on_pipeline_finished`:
/// CI-success rules (status "success") and the failure auto-issue
/// (status "failed" / "error"). "canceled" is a human decision and
/// triggers neither.
pub fn on_pipeline_finished(state: &AppState, pipeline: &CiPipeline) {
    match pipeline.status.as_str() {
        "success" => ci_success_rules(state, pipeline),
        "failed" | "error" => ci_failure_issue(state, pipeline),
        _ => {}
    }
}

fn ci_success_rules(state: &AppState, pipeline: &CiPipeline) {
    // Target issues: the ones linked to the PR (for pull_request
    // pipelines) plus the ones linked to the commits this build
    // covers — the range from the previous successful pipeline on
    // the same ref to this pipeline's commit ("fixed in this
    // build", OneDev O2). Without a previous success, just the
    // head commit's linked issues.
    let (actor, mut issue_ids) = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        let actor = match db::user_by_id(&conn, pipeline.actor_id) {
            Ok(Some(u)) => u,
            _ => return,
        };
        let mut ids: Vec<i64> = Vec::new();
        if pipeline.pr_id != 0 {
            if let Ok(issues) = db::issues_for_pr(&conn, pipeline.pr_id) {
                ids.extend(issues.iter().map(|i| i.id));
            }
        }
        (actor, {
            let repo = db::repo_by_id(&conn, pipeline.repo_id).ok().flatten();
            if let Some(repo) = repo {
                let disk = state.config.repos_dir.join(&repo.disk_path);
                let prev = db::previous_successful_pipeline(
                    &conn,
                    pipeline.repo_id,
                    &pipeline.ref_name,
                    pipeline.id,
                )
                .ok()
                .flatten();
                let exclusions: Vec<String> = prev.map(|p| vec![p.sha]).unwrap_or_default();
                let commits = git_ops::log_messages(
                    &disk,
                    &[pipeline.sha.clone()],
                    &exclusions,
                    200,
                );
                for (sha, _) in &commits {
                    if let Ok(linked) =
                        db::issue_ids_for_commit(&conn, pipeline.repo_id, sha)
                    {
                        ids.extend(linked);
                    }
                }
            }
            ids
        })
    };
    issue_ids.sort_unstable();
    issue_ids.dedup();
    apply_rules(
        state,
        pipeline.project_id,
        "ci_success",
        &pipeline.ref_name,
        &issue_ids,
        &actor,
        &format!("CIパイプライン #{} の成功", pipeline.number),
    );
}

fn ci_failure_issue(state: &AppState, pipeline: &CiPipeline) {
    let created: Option<(i64, i64)> = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        // One-shot guard: the marker check, the issue creation and
        // the marker write all happen under this single lock hold,
        // so even a double-fired finish hook creates one issue.
        if !db::ci_failure_issue_enabled(&conn, pipeline.project_id).unwrap_or(false) {
            return;
        }
        if db::ci_failure_issue_for_pipeline(&conn, pipeline.id)
            .ok()
            .flatten()
            .is_some()
        {
            return;
        }
        let project = match db::project_by_id(&conn, pipeline.project_id) {
            Ok(Some(p)) => p,
            _ => return,
        };
        let repo = match db::repo_by_id(&conn, pipeline.repo_id) {
            Ok(Some(r)) => r,
            _ => return,
        };
        let actor = match db::user_by_id(&conn, pipeline.actor_id) {
            Ok(Some(u)) => u,
            _ => return,
        };
        let trackers = db::list_trackers(&conn).unwrap_or_default();
        let tracker = match trackers.iter().find(|t| t.name == "バグ")
            .or_else(|| trackers.first())
        {
            Some(t) => t,
            None => return,
        };
        let status_id = match db::default_status_id(&conn) {
            Ok(Some(id)) => id,
            _ => return,
        };
        let jobs = db::list_ci_jobs(&conn, pipeline.id).unwrap_or_default();
        let failed_jobs: Vec<&str> = jobs
            .iter()
            .filter(|j| j.status == "failed")
            .map(|j| j.name.as_str())
            .collect();
        let failed_line = if failed_jobs.is_empty() {
            "（ジョブの失敗情報なし）".to_string()
        } else {
            failed_jobs.join(", ")
        };
        let pipeline_path = format!(
            "/{}/{}/pipelines/{}",
            project.key, repo.name, pipeline.number
        );
        let subject = format!(
            "CI失敗: パイプライン #{}（{}）",
            pipeline.number, pipeline.ref_name
        );
        let description = format!(
            "CIパイプラインが「{}」で終了しました。\n\n\
             - リポジトリ: {}\n\
             - イベント: {}\n\
             - ブランチ: {}\n\
             - コミット: {}\n\
             - 失敗したジョブ: {}\n\
             - パイプライン: [パイプライン #{}]({})\n",
            pipeline.status,
            repo.name,
            pipeline.event,
            pipeline.ref_name,
            pipeline.sha,
            failed_line,
            pipeline.number,
            pipeline_path,
        );
        let new = db::NewIssue {
            project_id: pipeline.project_id,
            tracker_id: tracker.id,
            status_id,
            subject,
            description,
            author_id: actor.id,
            assignee_id: Some(actor.id),
            priority: 2,
            start_date: None,
            due_date: None,
            estimated_hours: None,
            done_ratio: 0,
            parent_issue_id: None,
        };
        match db::create_issue(&conn, &new) {
            Ok(issue_id) => {
                let _ = db::record_ci_failure_issue(&conn, pipeline.id, issue_id);
                Some((issue_id, actor.id))
            }
            Err(_) => None,
        }
    };
    if let Some((issue_id, actor_id)) = created {
        crate::sarutahiko::emit(crate::sarutahiko::Event::issue(
            "issue.created",
            pipeline.project_id,
            actor_id,
            issue_id,
        ));
        crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::issue(
            "issue.created",
            pipeline.project_id,
            actor_id,
            issue_id,
        ));
    }
}
