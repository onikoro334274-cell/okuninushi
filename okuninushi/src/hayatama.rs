//! CI/CD core logic (DESIGN.md 5.10, docs/ci-design.md):
//! pipeline creation from the triggers, the job spec handed to
//! runners, log files with secret masking, log retention, and the
//! pipeline-finish hook that re-evaluates armed auto-merges. The
//! HTTP surfaces live in ci_api.rs (runner + REST) and ci_web.rs
//! (pages); the merge gate itself lives in db::merge_check.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::hayatama_config::{self, CiConfig};
use crate::db::{self, CiJob, CiPipeline, Project, PullRequest, Repository, User};
use crate::git_ops;
use crate::AppState;

pub const CONFIG_FILE_NAME: &str = ".okuninushi-ci.yml";

/// Read the CI config blob at `sha`.
pub fn read_config_blob(disk: &Path, sha: &str) -> Result<Vec<u8>, String> {
    git_ops::read_blob(disk, sha, CONFIG_FILE_NAME)
}
/// Per-job log cap, enforced on the runner and again on the server.
pub const MAX_LOG_BYTES: usize = 5 * 1024 * 1024;
/// Log files (not the pipeline/job metadata) are deleted after this
/// many days. The sweep runs at server startup and then piggybacks
/// on runner polling, at most once an hour (see `maybe_cleanup_logs`).
pub const LOG_RETENTION_DAYS: i64 = 90;
/// Config file size cap (the blob itself is read through
/// git_ops::read_blob, which caps at 2 MiB; the CI grammar rejects
/// anything larger than this before parsing).
pub const MAX_CONFIG_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------- config

pub enum ConfigRead {
    /// No `.okuninushi-ci.yml` at that commit: CI simply does not run.
    Missing,
    /// Present but unreadable as a config (parse/validation error,
    /// or too large). The message carries the line number when the
    /// parser could provide one.
    Invalid(String),
    Ok(String, CiConfig),
}

pub fn read_config_at(disk: &Path, sha: &str) -> ConfigRead {
    let bytes = match read_config_blob(disk, sha) {
        Ok(b) => b,
        Err(_) => return ConfigRead::Missing,
    };
    if bytes.len() > MAX_CONFIG_BYTES {
        return ConfigRead::Invalid(format!(
            "{CONFIG_FILE_NAME} is too large ({} bytes, max {MAX_CONFIG_BYTES})",
            bytes.len()
        ));
    }
    let text = String::from_utf8_lossy(&bytes).to_string();
    match hayatama_config::parse_config(&text) {
        Ok(cfg) => ConfigRead::Ok(text, cfg),
        Err(e) => ConfigRead::Invalid(e.to_string()),
    }
}

// ---------------------------------------------------------------- creation

/// Create a pipeline for (repo, sha, event) from the config stored
/// at that commit, unless an identical one is already queued or
/// running. Returns the pipeline when one was created (including
/// `error` pipelines for invalid configs).
///
/// - `branch` is the branch the branch filters apply to (the pushed
///   branch, or a PR's source branch). For the "tag" event it is the
///   tag name, which the config's `tags:` glob patterns filter.
/// - `wanted_event` is "push", "pull_request" or "tag"; the config's
///   `on` list decides whether the event produces a pipeline at all.
///   Manual runs bypass this function (they always run).
#[allow(clippy::too_many_arguments)]
pub fn create_pipeline_for_event(
    state: &AppState,
    project: &Project,
    repo: &Repository,
    disk: &Path,
    event: &str,
    branch: &str,
    sha: &str,
    pr_id: i64,
    actor_id: i64,
) -> Option<CiPipeline> {
    let (yaml, cfg) = match read_config_at(disk, sha) {
        ConfigRead::Missing => return None,
        ConfigRead::Invalid(message) => {
            return create_error_pipeline(state, project, repo, event, branch, sha, pr_id, actor_id, &message);
        }
        ConfigRead::Ok(y, c) => (y, c),
    };
    let enabled = match event {
        "push" => cfg.on_push,
        "pull_request" => cfg.on_pull_request,
        "tag" => cfg.tag_applies(branch),
        _ => false,
    };
    if !enabled {
        return None;
    }
    create_pipeline_from_config(state, project, repo, event, branch, sha, pr_id, actor_id, &yaml, &cfg)
}

/// Shared tail of pipeline creation: dedupe, branch filtering, row
/// and job insertion. Used by the event triggers and by manual runs
/// (which skip the `on` check but keep everything else).
#[allow(clippy::too_many_arguments)]
pub fn create_pipeline_from_config(
    state: &AppState,
    project: &Project,
    repo: &Repository,
    event: &str,
    branch: &str,
    sha: &str,
    pr_id: i64,
    actor_id: i64,
    yaml: &str,
    cfg: &CiConfig,
) -> Option<CiPipeline> {
    // Tag pipelines run every job: the per-job `branches` filters are
    // branch-oriented, and tag selection already happened through
    // the config-level `tags:` patterns.
    let jobs = if event == "tag" {
        cfg.jobs.iter().collect()
    } else {
        cfg.jobs_for_branch(branch)
    };
    if jobs.is_empty() {
        return None;
    }
    let conn = state.db.lock().ok()?;
    if db::ci_pipeline_active_exists(&conn, repo.id, sha, event, pr_id).unwrap_or(false) {
        return None;
    }
    let pipeline = db::create_ci_pipeline(
        &conn, project.id, repo.id, pr_id, event, branch, sha, "pending", "", yaml, actor_id,
    )
    .ok()?;
    // Job positions follow the effective stage order, then config
    // order inside a stage.
    let mut defs: Vec<&hayatama_config::CiJobDef> = jobs;
    defs.sort_by_key(|j| j.stage_index);
    for (pos, def) in defs.iter().enumerate() {
        let _ = db::create_ci_job(
            &conn,
            pipeline.id,
            &def.name,
            &def.stage,
            pos as i64,
            def.allow_failure,
        );
    }
    db::ci_pipeline_by_id(&conn, pipeline.id).ok().flatten()
}

fn create_error_pipeline(
    state: &AppState,
    project: &Project,
    repo: &Repository,
    event: &str,
    branch: &str,
    sha: &str,
    pr_id: i64,
    actor_id: i64,
    message: &str,
) -> Option<CiPipeline> {
    let conn = state.db.lock().ok()?;
    if db::ci_pipeline_active_exists(&conn, repo.id, sha, event, pr_id).unwrap_or(false) {
        return None;
    }
    // The raw file (when readable at all) is kept for the detail
    // page; an oversized/unreadable file leaves the snapshot empty.
    let disk = state.config.repos_dir.join(&repo.disk_path);
    let yaml = read_config_blob(&disk, sha)
        .map(|b| String::from_utf8_lossy(&b).to_string())
        .unwrap_or_default();
    db::create_ci_pipeline(
        &conn, project.id, repo.id, pr_id, event, branch, sha, "error", message, &yaml, actor_id,
    )
    .ok()
}

// ---------------------------------------------------------------- triggers

/// Push trigger, called from the git transport's post-push
/// processing for every changed ref (HTTP and SSH pushes converge
/// there). Branch pushes create the push pipeline and, when an open
/// PR has the pushed branch as its source, the PR pipeline. Tag
/// pushes create a "tag" pipeline when the config opts
/// in with `on: [tag]` (plus the optional `tags:` glob filter).
pub fn on_push(
    state: &AppState,
    project_id: i64,
    repo_id: i64,
    repo_path: &Path,
    actor: &User,
    refname: &str,
    new_sha: &str,
) {
    let (event, branch) = if let Some(tag) = refname.strip_prefix("refs/tags/") {
        ("tag", tag)
    } else if let Some(branch) = refname.strip_prefix("refs/heads/") {
        ("push", branch)
    } else {
        return;
    };
    let (project, repo) = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        let project = db::project_by_id(&conn, project_id).ok().flatten();
        let repo = db::repo_by_id(&conn, repo_id).ok().flatten();
        match (project, repo) {
            (Some(p), Some(r)) => (p, r),
            _ => return,
        }
    };
    create_pipeline_for_event(
        state, &project, &repo, repo_path, event, branch, new_sha, 0, actor.id,
    );
    if event == "tag" {
        return;
    }
    // PR synchronize: open PRs whose source is this branch get a
    // pull_request pipeline for the same commit.
    let prs = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        db::list_pull_requests(&conn, repo_id, Some("open")).unwrap_or_default()
    };
    for pr in prs.iter().filter(|p| p.source_branch == branch) {
        create_pipeline_for_event(
            state, &project, &repo, repo_path, "pull_request", branch, new_sha, pr.id, actor.id,
        );
    }
}

/// PR create / reopen trigger: a pull_request pipeline for the
/// source branch's current tip.
pub fn on_pr_changed(state: &AppState, pr: &PullRequest, actor_id: i64) {
    let (project, repo) = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        let repo = db::repo_by_id(&conn, pr.repository_id).ok().flatten();
        let project = repo
            .as_ref()
            .and_then(|r| db::project_by_id(&conn, r.project_id).ok().flatten());
        match (project, repo) {
            (Some(p), Some(r)) => (p, r),
            _ => return,
        }
    };
    let disk = state.config.repos_dir.join(&repo.disk_path);
    let Some(sha) = crate::pulls_web::pr_source_tip(state, pr, &disk) else {
        return;
    };
    create_pipeline_for_event(
        state, &project, &repo, &disk, "pull_request", &pr.source_branch, &sha, pr.id, actor_id,
    );
}

/// Merge-completion trigger: merges bypass receive-pack (plumbing),
/// so the push pipeline for the target branch is enqueued here,
/// next to `set_pr_merged` in every merge path.
pub fn on_merge_completed(state: &AppState, pr: &PullRequest, new_sha: &str, actor: &User) {
    let (project, repo) = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        let repo = db::repo_by_id(&conn, pr.repository_id).ok().flatten();
        let project = repo
            .as_ref()
            .and_then(|r| db::project_by_id(&conn, r.project_id).ok().flatten());
        match (project, repo) {
            (Some(p), Some(r)) => (p, r),
            _ => return,
        }
    };
    let disk = state.config.repos_dir.join(&repo.disk_path);
    create_pipeline_for_event(
        state, &project, &repo, &disk, "push", &pr.target_branch, new_sha, 0, actor.id,
    );
}

// ---------------------------------------------------------------- job spec

/// Everything a runner needs to execute one job, assembled at claim
/// time (variable resolution and protected filtering happen here, on
/// the server, so the runner never sees variables it must not have).
pub struct JobSpec {
    pub pipeline_id: i64,
    pub pipeline_number: i64,
    pub job_id: i64,
    pub job_name: String,
    pub project_key: String,
    pub repo_name: String,
    pub repo_id: i64,
    pub event: String,
    pub ref_name: String,
    pub sha: String,
    pub script: Vec<String>,
    /// Cleanup commands the runner executes after the script,
    /// whatever its result.
    pub after_script: Vec<String>,
    /// Artifact paths + expiry the runner uploads at job end
    /// when configured. None when the job declares no artifacts.
    pub artifacts: Option<crate::hayatama_config::CiArtifactsDef>,
    /// Names of sibling jobs whose artifacts this job downloads
    /// into its workspace after checkout; empty when
    /// the job declares no `downloads:`.
    pub downloads: Vec<String>,
    pub timeout_secs: i64,
    pub env: Vec<(String, String)>,
    /// Raw values of masked project variables (length >= 3), for
    /// log masking on the runner and again on the server.
    pub masked_values: Vec<String>,
}

pub fn build_job_spec(
    state: &AppState,
    pipeline: &CiPipeline,
    job: &CiJob,
) -> Option<JobSpec> {
    let conn = state.db.lock().ok()?;
    let project = db::project_by_id(&conn, pipeline.project_id).ok().flatten()?;
    let repo = db::repo_by_id(&conn, pipeline.repo_id).ok().flatten()?;
    let cfg = hayatama_config::parse_config(&pipeline.config_yaml).ok()?;
    let def = cfg.jobs.iter().find(|j| j.name == job.name)?;
    let actor_login = db::user_by_id(&conn, pipeline.actor_id)
        .ok()
        .flatten()
        .map(|u| u.login)
        .unwrap_or_default();

    // Environment, lowest precedence first: built-ins, config
    // `variables`, job `env`, then project variables (which win).
    let mut env: Vec<(String, String)> = Vec::new();
    let mut set = |env: &mut Vec<(String, String)>, k: &str, v: String| {
        if let Some(slot) = env.iter_mut().find(|(ek, _)| ek == k) {
            slot.1 = v;
        } else {
            env.push((k.to_string(), v));
        }
    };
    let pipeline_source = match pipeline.event.as_str() {
        "pull_request" => "merge_request_event",
        other => other,
    };
    for (k, v) in [
        ("OKUNINUSHI_CI", "1".to_string()),
        ("CI", "true".to_string()),
        ("OKUNINUSHI_PROJECT_KEY", project.key.clone()),
        ("OKUNINUSHI_REPO", repo.name.clone()),
        ("OKUNINUSHI_REF", pipeline.ref_name.clone()),
        ("OKUNINUSHI_SHA", pipeline.sha.clone()),
        ("OKUNINUSHI_EVENT", pipeline.event.clone()),
        ("OKUNINUSHI_PIPELINE_ID", pipeline.id.to_string()),
        ("OKUNINUSHI_JOB_NAME", job.name.clone()),
        ("OKUNINUSHI_ACTOR", actor_login),
        ("CI_COMMIT_BRANCH", pipeline.ref_name.clone()),
        ("CI_COMMIT_SHA", pipeline.sha.clone()),
        ("CI_PIPELINE_SOURCE", pipeline_source.to_string()),
    ] {
        set(&mut env, k, v);
    }
    if pipeline.event == "tag" {
        set(&mut env, "CI_COMMIT_TAG", pipeline.ref_name.clone());
    }
    for (k, v) in &cfg.variables {
        set(&mut env, k, v.clone());
    }
    for (k, v) in &def.env {
        set(&mut env, k, v.clone());
    }
    // Protected variables are released only to pipelines running on
    // the repository's default branch via push/manual events.
    let protected_ok = (pipeline.event == "push" || pipeline.event == "manual")
        && pipeline.ref_name == repo.default_branch;
    let mut masked_values = Vec::new();
    for var in db::list_ci_variables(&conn, project.id).unwrap_or_default() {
        if var.masked && var.value.chars().count() >= 3 {
            masked_values.push(var.value.clone());
        }
        if var.protected && !protected_ok {
            continue;
        }
        set(&mut env, &var.key, var.value.clone());
    }
    let timeout_secs = def
        .timeout_minutes
        .unwrap_or(cfg.timeout_minutes)
        .clamp(1, hayatama_config::MAX_TIMEOUT_MINUTES)
        * 60;
    Some(JobSpec {
        pipeline_id: pipeline.id,
        pipeline_number: pipeline.number,
        job_id: job.id,
        job_name: job.name.clone(),
        project_key: project.key.clone(),
        repo_name: repo.name.clone(),
        repo_id: repo.id,
        event: pipeline.event.clone(),
        ref_name: pipeline.ref_name.clone(),
        sha: pipeline.sha.clone(),
        script: def.script.clone(),
        after_script: def.after_script.clone(),
        artifacts: def.artifacts.clone(),
        downloads: def.downloads.clone(),
        timeout_secs,
        env,
        masked_values,
    })
}

// ---------------------------------------------------------------- logs

/// Log file location, relative to the data dir (stored on the job
/// row) and absolute.
pub fn log_rel_path(pipeline_id: i64, job_id: i64) -> String {
    format!("ci/logs/{pipeline_id}/{job_id}.log")
}

pub fn log_abs_path(data_dir: &Path, pipeline_id: i64, job_id: i64) -> PathBuf {
    data_dir.join("ci").join("logs").join(pipeline_id.to_string()).join(format!("{job_id}.log"))
}

/// Replace masked secret values with `***`. Values shorter than 3
/// characters are never masked (they would redact half the log).
pub fn mask_secrets(text: &str, masked_values: &[String]) -> String {
    let mut out = text.to_string();
    for v in masked_values {
        if v.chars().count() >= 3 {
            out = out.replace(v.as_str(), "***");
        }
    }
    out
}

/// Append a log chunk for a job, masking secrets and enforcing the
/// per-job cap. Returns the job's total stored byte count.
pub fn append_log(
    state: &AppState,
    pipeline: &CiPipeline,
    job: &CiJob,
    chunk: &str,
) -> std::io::Result<i64> {
    let masked_values = {
        let conn = state.db.lock().map_err(|_| std::io::Error::other("db lock poisoned"))?;
        db::list_ci_variables(&conn, pipeline.project_id)
            .unwrap_or_default()
            .iter()
            .filter(|v| v.masked)
            .map(|v| v.value.clone())
            .collect::<Vec<_>>()
    };
    let text = mask_secrets(chunk, &masked_values);
    let path = log_abs_path(&state.config.data_dir, pipeline.id, job.id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let current = std::fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    let mut total = current;
    if current >= MAX_LOG_BYTES {
        // Cap reached: discard the chunk (the runner truncates on
        // its side too and marks the log).
        return Ok(total as i64);
    }
    let room = MAX_LOG_BYTES - current;
    let bytes = text.as_bytes();
    if bytes.len() <= room {
        file.write_all(bytes)?;
        total += bytes.len();
    } else {
        file.write_all(&bytes[..room])?;
        total += room;
    }
    file.flush()?;
    let rel = log_rel_path(pipeline.id, job.id);
    if let Ok(conn) = state.db.lock() {
        let _ = db::set_ci_job_log(&conn, job.id, &rel, total as i64);
    }
    Ok(total as i64)
}

/// Read a job's log, returning at most the last `max_lines` lines
/// unless `full` is set. Missing file = empty log.
pub fn read_log(data_dir: &Path, pipeline_id: i64, job_id: i64, full: bool, max_lines: usize) -> String {
    let path = log_abs_path(data_dir, pipeline_id, job_id);
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    if full {
        return content;
    }
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() <= max_lines {
        return content;
    }
    lines[lines.len() - max_lines..].join("\n") + "\n"
}

// ---------------------------------------------------------------- retention

/// Delete log files older than LOG_RETENTION_DAYS. Only files are
/// removed; pipeline/job metadata stays (the log page then shows an
/// empty log with a retention note). Returns the number of files
/// deleted.
pub fn cleanup_old_logs(data_dir: &Path) -> usize {
    let root = data_dir.join("ci").join("logs");
    let cutoff = std::time::SystemTime::now()
        - std::time::Duration::from_secs((LOG_RETENTION_DAYS * 86_400) as u64);
    let mut deleted = 0;
    let Ok(pipelines) = std::fs::read_dir(&root) else {
        return 0;
    };
    for entry in pipelines.flatten() {
        let Ok(files) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for file in files.flatten() {
            let old = file
                .metadata()
                .and_then(|m| m.modified())
                .map(|t| t < cutoff)
                .unwrap_or(false);
            if old && std::fs::remove_file(file.path()).is_ok() {
                deleted += 1;
            }
        }
    }
    deleted
}

static LAST_LOG_CLEANUP: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Expire pipelines no runner is claiming (see
/// db::expire_unclaimed_ci_pipelines). Expired pipelines are
/// terminal, so armed auto-merges are re-evaluated for them just
/// like for finished ones (they disarm with the CI-failure note).
pub fn expire_unclaimed(state: &AppState, repo_id: Option<i64>) {
    let expired = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        db::expire_unclaimed_ci_pipelines(
            &conn,
            repo_id,
            db::ci_unclaimed_timeout_secs(),
        )
        .unwrap_or_default()
    };
    for p in &expired {
        on_pipeline_finished(state, p);
    }
}

static LAST_UNCLAIMED_SWEEP: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);

/// Piggyback the unclaimed-pipeline sweep on runner polling, at
/// most once an hour. (Merge evaluation and the PR checks section
/// run the sweep directly, unthrottled, for their repository.)
pub fn maybe_expire_unclaimed(state: &AppState) {
    let now = db::now_unix();
    let last = LAST_UNCLAIMED_SWEEP.load(std::sync::atomic::Ordering::Relaxed);
    if now - last < 3600 {
        return;
    }
    if LAST_UNCLAIMED_SWEEP
        .compare_exchange(last, now, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed)
        .is_ok()
    {
        expire_unclaimed(state, None);
    }
}

// ---------------------------------------------------------------- artifacts

/// Per-file artifact cap, enforced on upload (the runner skips
/// larger files with a log line as well).
pub const MAX_ARTIFACT_BYTES: usize = 100 * 1024 * 1024;
/// Per-job total artifact cap.
pub const MAX_ARTIFACT_TOTAL_BYTES: usize = 500 * 1024 * 1024;

/// On-disk location of one artifact, under the data dir. The name
/// is the checkout-relative path the runner reported; it is
/// validated at upload time (relative, no `..`), so joining it here
/// cannot escape the artifacts root.
pub fn artifact_abs_path(data_dir: &Path, pipeline_id: i64, job_id: i64, name: &str) -> PathBuf {
    data_dir
        .join("ci")
        .join("artifacts")
        .join(pipeline_id.to_string())
        .join(job_id.to_string())
        .join(name)
}

/// Whether an artifact name is safe to store: a relative path with
/// no empty, `.` or `..` components and no backslashes.
pub fn valid_artifact_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 300
        && !name.starts_with('/')
        && !name.contains('\\')
        && name
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Delete expired artifacts (row + file). Returns the number of
/// artifacts removed.
pub fn cleanup_expired_artifacts(state: &AppState) -> usize {
    let expired = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return 0,
        };
        db::expired_ci_artifacts(&conn, db::now_unix()).unwrap_or_default()
    };
    let mut removed = 0;
    for art in &expired {
        let path = artifact_abs_path(&state.config.data_dir, art.pipeline_id, art.job_id, &art.name);
        let _ = std::fs::remove_file(&path);
        if let Ok(conn) = state.db.lock() {
            if db::delete_ci_artifact(&conn, art.id).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

static LAST_ARTIFACT_CLEANUP: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Piggyback the artifact expiry sweep on runner polling, at most
/// once an hour (same pattern as the log retention sweep).
pub fn maybe_cleanup_artifacts(state: &AppState) {
    let now = db::now_unix();
    let last = LAST_ARTIFACT_CLEANUP.load(std::sync::atomic::Ordering::Relaxed);
    if now - last < 3600 {
        return;
    }
    if LAST_ARTIFACT_CLEANUP
        .compare_exchange(last, now, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed)
        .is_ok()
    {
        cleanup_expired_artifacts(state);
    }
}

/// Piggyback the retention sweep on runner polling, at most once
/// an hour (the startup sweep is called directly from main).
pub fn maybe_cleanup_logs(state: &AppState) {
    let now = db::now_unix();
    let last = LAST_LOG_CLEANUP.load(std::sync::atomic::Ordering::Relaxed);
    if now - last < 3600 {
        return;
    }
    if LAST_LOG_CLEANUP
        .compare_exchange(last, now, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed)
        .is_ok()
    {
        cleanup_old_logs(&state.config.data_dir);
    }
}

// ---------------------------------------------------------------- finish hook

/// Called after a job finish has been recomputed: when a pipeline
/// reaches a terminal state, armed auto-merges whose PR head is the
/// pipeline's commit are re-evaluated (the attempt itself re-checks
/// everything through db::merge_check and runs as the arming user).
pub fn on_pipeline_finished(state: &AppState, pipeline: &CiPipeline) {
    if !matches!(pipeline.status.as_str(), "success" | "failed" | "canceled" | "error") {
        return;
    }
    // Notifications: the PR author hears the result of
    // CI on their own PR (canceled stays silent inside the
    // generator, like the automation hook).
    {
        if let Ok(conn) = state.db.lock() {
            crate::kotoshironushi::ci_finished(state, &conn, pipeline);
        }
    }
    let pr_ids: Vec<i64> = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        let repo = match db::repo_by_id(&conn, pipeline.repo_id) {
            Ok(Some(r)) => r,
            _ => return,
        };
        let disk = state.config.repos_dir.join(&repo.disk_path);
        let mut ids = Vec::new();
        if pipeline.pr_id != 0 {
            if db::auto_merge_arm(&conn, pipeline.pr_id).ok().flatten().is_some() {
                ids.push(pipeline.pr_id);
            }
        }
        for pr in db::list_pull_requests(&conn, pipeline.repo_id, Some("open")).unwrap_or_default() {
            if pr.id == pipeline.pr_id {
                continue;
            }
            if db::auto_merge_arm(&conn, pr.id).ok().flatten().is_none() {
                continue;
            }
            // Cross-repository PRs compare against the head
            // materialized in this repository (no fetch here —
            // the merge attempt refreshes before deciding).
            let tip = match db::pr_head_repo_id(&conn, pr.id) {
                Ok(Some(_)) => git_ops::ref_tip(
                    &disk,
                    &format!("refs/pull-heads/{}", pr.id),
                ),
                _ => git_ops::branch_tip(&disk, &pr.source_branch),
            };
            if tip.as_deref() == Some(pipeline.sha.as_str()) {
                ids.push(pr.id);
            }
        }
        ids
    };
    for pr_id in pr_ids {
        crate::pulls_web::attempt_auto_merge_ci(state, pr_id);
    }
    // Automation: CI-success transition rules and the
    // CI-failure auto-issue hang off the same terminal hook.
    crate::automation::on_pipeline_finished(state, pipeline);
    // Webhook fan-out: every terminal pipeline is a
    // ci.completed event, whatever the outcome was.
    crate::kotoshironushi_hooks::emit(crate::kotoshironushi_hooks::Event::ci(
        pipeline.project_id,
        pipeline.actor_id,
        pipeline.id,
    ));
}


