//! CI runner API and the REST pipeline endpoints (DESIGN.md 5.10).
//!
//! Runner endpoints accept ONLY runner tokens (Bearer). A runner
//! token is never valid for the user API, the web UI or pushes, and
//! user credentials are never valid here — the two credential kinds
//! live in separate tables and are checked by separate code paths.
//!
//! User-facing REST endpoints (list / manual run / rerun / cancel)
//! use the normal API auth via api::api_user.

use kunitokotachi::{Request, Response};

use crate::futsunushi;
use crate::hayatama;
use crate::hayatama_config;
use crate::db::{self, CiPipeline, CiRunner};
use crate::AppState;

// ---------------------------------------------------------------- helpers

fn jstr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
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
    out.push('"');
    out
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

/// Minimal field extraction for the small, well-formed JSON bodies
/// these endpoints receive (produced by the runner and API clients).
fn json_str_field(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut rest = body;
    loop {
        let idx = rest.find(&needle)?;
        let after = &rest[idx + needle.len()..];
        let after = after.trim_start();
        let Some(after) = after.strip_prefix(':') else {
            rest = &rest[idx + needle.len()..];
            continue;
        };
        let after = after.trim_start();
        if let Some(quoted) = after.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = quoted.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => return Some(out),
                    '\\' => match chars.next() {
                        Some('n') => out.push('\n'),
                        Some('r') => out.push('\r'),
                        Some('t') => out.push('\t'),
                        Some('"') => out.push('"'),
                        Some('\\') => out.push('\\'),
                        Some('/') => out.push('/'),
                        Some(other) => {
                            out.push('\\');
                            out.push(other);
                        }
                        None => return None,
                    },
                    c => out.push(c),
                }
            }
            return None;
        }
        // Unquoted scalar (number / bool / null): read to , or }.
        let end = after
            .find(|c: char| c == ',' || c == '}' || c == ']')
            .unwrap_or(after.len());
        return Some(after[..end].trim().to_string());
    }
}

fn json_i64_field(body: &str, key: &str) -> Option<i64> {
    json_str_field(body, key)?.parse().ok()
}

// ---------------------------------------------------------------- runner auth

fn runner_auth(state: &AppState, req: &Request) -> Result<CiRunner, Response> {
    let authz = req.headers.get("authorization");
    let token = authz
        .and_then(|a| a.strip_prefix("Bearer "))
        .map(|t| t.trim().to_string())
        .ok_or_else(|| api_err(401, "runner token required"))?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    db::hayatama_by_token_hash(&conn, &futsunushi::sha256_hex(&token))
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(401, "invalid runner token"))
}

// ---------------------------------------------------------------- runner API

pub async fn runner_heartbeat(state: AppState, req: Request) -> Response {
    let runner = match runner_auth(&state, &req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if let Ok(conn) = state.db.lock() {
        let _ = db::touch_hayatama(&conn, runner.id);
    }
    hayatama::maybe_expire_unclaimed(&state);
    hayatama::maybe_run_schedules(&state);
    api_json(200, "{}".to_string())
}

pub async fn runner_next_job(state: AppState, req: Request) -> Response {
    let runner = match runner_auth(&state, &req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    hayatama::maybe_cleanup_logs(&state);
    hayatama::maybe_cleanup_artifacts(&state);
    hayatama::maybe_expire_unclaimed(&state);
    hayatama::maybe_run_schedules(&state);
    let claimed = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        let _ = db::touch_hayatama(&conn, runner.id);
        match db::claim_next_ci_job(&conn, runner.id) {
            Ok(v) => v,
            Err(_) => return api_err(500, "db error"),
        }
    };
    let Some((pipeline, job)) = claimed else {
        return Response::bytes(204, "application/json", Vec::new());
    };
    match hayatama::build_job_spec(&state, &pipeline, &job) {
        Some(spec) => {
            let env_items: Vec<String> = spec
                .env
                .iter()
                .map(|(k, v)| format!("{}:{}", jstr(k), jstr(v)))
                .collect();
            let script_items: Vec<String> = spec.script.iter().map(|s| jstr(s)).collect();
            let after_items: Vec<String> =
                spec.after_script.iter().map(|s| jstr(s)).collect();
            let artifacts_json = match &spec.artifacts {
                Some(def) => {
                    let paths: Vec<String> = def.paths.iter().map(|p| jstr(p)).collect();
                    let expire = def
                        .expire_in_days
                        .map(|d| d.to_string())
                        .unwrap_or_else(|| "null".to_string());
                    format!(
                        "{{\"paths\":[{}],\"expire_in_days\":{}}}",
                        paths.join(","),
                        expire
                    )
                }
                None => "null".to_string(),
            };
            let masked_items: Vec<String> =
                spec.masked_values.iter().map(|s| jstr(s)).collect();
            let download_items: Vec<String> =
                spec.downloads.iter().map(|s| jstr(s)).collect();
            // Cache / services / matrix (DESIGN.md 5.44). Older
            // runners ignore the extra fields; a spec without
            // them is exactly the pre-5.44 shape.
            let cache_json = match &spec.cache {
                Some(def) => {
                    let paths: Vec<String> = def.paths.iter().map(|p| jstr(p)).collect();
                    let restore: Vec<String> =
                        def.restore_keys.iter().map(|p| jstr(p)).collect();
                    format!(
                        "{{\"key\":{},\"restore_keys\":[{}],\"paths\":[{}]}}",
                        jstr(&def.key),
                        restore.join(","),
                        paths.join(",")
                    )
                }
                None => "null".to_string(),
            };
            let service_items: Vec<String> = spec
                .services
                .iter()
                .map(|s| {
                    let env_items: Vec<String> = s
                        .env
                        .iter()
                        .map(|(k, v)| format!("{}:{}", jstr(k), jstr(v)))
                        .collect();
                    let port = s
                        .port
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "null".to_string());
                    format!(
                        "{{\"name\":{},\"command\":{},\"env\":{{{}}},\"port\":{},\"wait_secs\":{}}}",
                        jstr(&s.name),
                        jstr(&s.command),
                        env_items.join(","),
                        port,
                        s.wait_secs
                    )
                })
                .collect();
            let matrix_items: Vec<String> = spec
                .matrix
                .iter()
                .map(|(k, v)| format!("{}:{}", jstr(k), jstr(v)))
                .collect();
            // Isolation (DESIGN.md 5.45). An additive field like
            // the 5.44 ones: older runners ignore it (and run the
            // job unisolated, the pre-5.45 behaviour — operators
            // who rely on isolation must run a current runner).
            let isolation_json = match &spec.isolation {
                Some(def) => {
                    let num = |v: Option<String>| v.unwrap_or_else(|| "null".to_string());
                    format!(
                        "{{\"mode\":\"torifune\",\"image\":{},\"memory_bytes\":{},\"cpu\":{},\"pids\":{}}}",
                        jstr(&def.image),
                        num(def.memory_bytes.map(|v| v.to_string())),
                        num(def.cpu.map(|v| {
                            if v.fract() == 0.0 {
                                format!("{}", v as i64)
                            } else {
                                format!("{v}")
                            }
                        })),
                        num(def.pids.map(|v| v.to_string())),
                    )
                }
                None => "null".to_string(),
            };
            api_json(
                200,
                format!(
                    "{{\"job_id\":{},\"job_name\":{},\"pipeline_id\":{},\"pipeline_number\":{},\
                     \"project_key\":{},\"repo\":{},\"repo_id\":{},\"event\":{},\
                     \"ref\":{},\"sha\":{},\"clone_path\":{},\
                     \"script\":[{}],\"after_script\":[{}],\"artifacts\":{},\
                     \"downloads\":[{}],\"retry\":{},\"cache\":{},\
                     \"services\":[{}],\"matrix\":{{{}}},\"isolation\":{},\
                     \"timeout_secs\":{},\"env\":{{{}}},\
                     \"masked_values\":[{}]}}",
                    spec.job_id,
                    jstr(&spec.job_name),
                    spec.pipeline_id,
                    spec.pipeline_number,
                    jstr(&spec.project_key),
                    jstr(&spec.repo_name),
                    spec.repo_id,
                    jstr(&spec.event),
                    jstr(&spec.ref_name),
                    jstr(&spec.sha),
                    jstr(&format!("/{}/{}.git", spec.project_key, spec.repo_name)),
                    script_items.join(","),
                    after_items.join(","),
                    artifacts_json,
                    download_items.join(","),
                    spec.retry,
                    cache_json,
                    service_items.join(","),
                    matrix_items.join(","),
                    isolation_json,
                    spec.timeout_secs,
                    env_items.join(","),
                    masked_items.join(","),
                ),
            )
        }
        None => {
            // The stored config snapshot no longer parses (should
            // not happen — it was validated at creation). Fail the
            // job rather than leaving it running forever.
            let finished = {
                if let Ok(conn) = state.db.lock() {
                    let _ = db::finish_ci_job(&conn, job.id, "failed", -1);
                    let _ = db::recompute_ci_pipeline(&conn, pipeline.id);
                    db::ci_pipeline_by_id(&conn, pipeline.id).ok().flatten()
                } else {
                    None
                }
            };
            if let Some(p) = finished {
                hayatama::on_pipeline_finished(&state, &p);
            }
            Response::bytes(204, "application/json", Vec::new())
        }
    }
}

/// Shared guard for the log/finish endpoints: the job must exist,
/// be running, and belong to this runner.
fn load_runner_job(
    state: &AppState,
    req: &Request,
    runner: &CiRunner,
) -> Result<(CiPipeline, db::CiJob), Response> {
    let job_id: i64 = req
        .param("id")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| api_err(404, "job not found"))?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let job = db::ci_job_by_id(&conn, job_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "job not found"))?;
    if job.runner_id != runner.id {
        return Err(api_err(403, "job is claimed by another runner"));
    }
    if job.status != "running" {
        return Err(api_err(409, "job is not running"));
    }
    let pipeline = db::ci_pipeline_by_id(&conn, job.pipeline_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "pipeline not found"))?;
    Ok((pipeline, job))
}

pub async fn runner_job_log(state: AppState, req: Request) -> Response {
    let runner = match runner_auth(&state, &req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (pipeline, job) = match load_runner_job(&state, &req, &runner) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Ok(conn) = state.db.lock() {
        let _ = db::touch_hayatama(&conn, runner.id);
    }
    let body = String::from_utf8_lossy(req.body()).to_string();
    let text = json_str_field(&body, "text").unwrap_or_default();
    if !text.is_empty() {
        if hayatama::append_log(&state, &pipeline, &job, &text).is_err() {
            return api_err(500, "could not store log");
        }
    }
    // The cancel signal rides on this response: when the pipeline
    // was canceled, the runner kills the job's process group.
    let canceled = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        db::ci_pipeline_by_id(&conn, pipeline.id)
            .map(|p| p.map(|p| p.status == "canceled").unwrap_or(false))
            .unwrap_or(false)
    };
    api_json(200, format!("{{\"cancel\":{canceled}}}"))
}

pub async fn runner_job_finish(state: AppState, req: Request) -> Response {
    let runner = match runner_auth(&state, &req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (pipeline, job) = match load_runner_job(&state, &req, &runner) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let status = json_str_field(&body, "status").unwrap_or_else(|| "failed".to_string());
    if !matches!(status.as_str(), "success" | "failed" | "canceled") {
        return api_err(400, "status must be success, failed or canceled");
    }
    let exit_code = json_i64_field(&body, "exit_code").unwrap_or(-1);
    let pipeline_after = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        let _ = db::touch_hayatama(&conn, runner.id);
        if db::finish_ci_job(&conn, job.id, &status, exit_code).is_err() {
            return api_err(500, "db error");
        }
        match db::recompute_ci_pipeline(&conn, pipeline.id) {
            Ok(_) => db::ci_pipeline_by_id(&conn, pipeline.id).ok().flatten(),
            Err(_) => return api_err(500, "db error"),
        }
    };
    if let Some(p) = pipeline_after {
        hayatama::on_pipeline_finished(&state, &p);
    }
    api_json(200, "{}".to_string())
}

/// Artifact upload (see
/// docs/ci-design.md section 10): one file per request,
/// the raw bytes as the body and the checkout-relative path in the
/// `X-Artifact-Path` header (percent-encoded). The job must be
/// running and claimed by this runner, like log/finish.
pub async fn runner_job_artifact(state: AppState, req: Request) -> Response {
    let runner = match runner_auth(&state, &req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (pipeline, job) = match load_runner_job(&state, &req, &runner) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let raw_name = req
        .headers
        .get("x-artifact-path")
        .unwrap_or("")
        .to_string();
    let name = kunitokotachi::http::percent_decode(&raw_name);
    if !hayatama::valid_artifact_name(&name) {
        return api_err(400, "invalid artifact path");
    }
    // The expiry comes from the job's own config (re-parsed from the
    // pipeline snapshot), never from the request.
    let expire_days = hayatama_config::parse_config(&pipeline.config_yaml)
        .ok()
        .and_then(|cfg| {
            cfg.jobs
                .iter()
                .find(|j| j.name == job.name)
                .and_then(|j| j.artifacts.as_ref())
                .and_then(|a| a.expire_in_days)
        });
    let body = req.body();
    if body.len() > hayatama::MAX_ARTIFACT_BYTES {
        return api_err(413, "artifact exceeds the per-file size limit");
    }
    let (existing_total, already) = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        let arts = db::list_ci_artifacts(&conn, pipeline.id).unwrap_or_default();
        let total: i64 = arts.iter().filter(|a| a.job_id == job.id).map(|a| a.size).sum();
        let dup = arts
            .iter()
            .find(|a| a.job_id == job.id && a.name == name)
            .map(|a| a.id);
        (total, dup)
    };
    if existing_total + body.len() as i64 > hayatama::MAX_ARTIFACT_TOTAL_BYTES as i64 {
        return api_err(413, "artifact total for this job exceeds the size limit");
    }
    let path = hayatama::artifact_abs_path(&state.config.data_dir, pipeline.id, job.id, &name);
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return api_err(500, "could not store artifact");
        }
    }
    if std::fs::write(&path, body).is_err() {
        return api_err(500, "could not store artifact");
    }
    let expires_at = expire_days
        .map(|d| db::now_unix() + d * 86_400)
        .unwrap_or(0);
    let stored = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        // Re-uploading the same path replaces the previous row.
        if let Some(old_id) = already {
            let _ = db::delete_ci_artifact(&conn, old_id);
        }
        db::create_ci_artifact(&conn, job.id, pipeline.id, &name, body.len() as i64, expires_at)
    };
    match stored {
        Ok(a) => api_json(
            201,
            format!(
                "{{\"id\":{},\"name\":{},\"size\":{}}}",
                a.id,
                jstr(&a.name),
                a.size
            ),
        ),
        Err(_) => api_err(500, "db error"),
    }
}

/// The `downloads:` job names declared for `job` in the pipeline's
/// config snapshot. Empty when the job downloads nothing.
fn declared_downloads(pipeline: &CiPipeline, job: &db::CiJob) -> Vec<String> {
    hayatama_config::parse_config(&pipeline.config_yaml)
        .ok()
        .and_then(|cfg| {
            cfg.jobs
                .iter()
                .find(|j| j.name == job.name)
                .map(|j| j.downloads.clone())
        })
        .unwrap_or_default()
}

/// Artifact download for downstream jobs: the list endpoint. Returns every artifact of
/// THIS pipeline whose producing job is named in the requesting
/// job's `downloads:` — artifacts of jobs the requester did not
/// name are never listed, so nothing leaks across jobs that were
/// not declared. Same runner guard as log/finish (the job must be
/// running and claimed by this runner).
pub async fn runner_job_download_list(state: AppState, req: Request) -> Response {
    let runner = match runner_auth(&state, &req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (pipeline, job) = match load_runner_job(&state, &req, &runner) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let wanted = declared_downloads(&pipeline, &job);
    let items: Vec<String> = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        let jobs = db::list_ci_jobs(&conn, pipeline.id).unwrap_or_default();
        let name_of: std::collections::HashMap<i64, String> =
            jobs.iter().map(|j| (j.id, j.name.clone())).collect();
        db::list_ci_artifacts(&conn, pipeline.id)
            .unwrap_or_default()
            .iter()
            .filter(|a| {
                name_of
                    .get(&a.job_id)
                    .map(|n| wanted.contains(n))
                    .unwrap_or(false)
            })
            .map(|a| {
                format!(
                    "{{\"id\":{},\"job_name\":{},\"name\":{},\"size\":{}}}",
                    a.id,
                    jstr(name_of.get(&a.job_id).map(|s| s.as_str()).unwrap_or("")),
                    jstr(&a.name),
                    a.size
                )
            })
            .collect()
    };
    api_json(200, format!("{{\"artifacts\":[{}]}}", items.join(",")))
}

/// Artifact download for downstream jobs: one file's
/// raw bytes. The artifact must belong to the same pipeline and
/// its producing job must be named in the requesting job's
/// `downloads:`; anything else is a plain 404 (the list endpoint
/// is the only discovery surface). An artifact row whose file has
/// already been swept (expiry) is likewise a 404, which the
/// runner treats as "no artifacts available" and fails the job
/// before its script runs (see docs/ci-guide.md).
pub async fn runner_job_download_file(state: AppState, req: Request) -> Response {
    let runner = match runner_auth(&state, &req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (pipeline, job) = match load_runner_job(&state, &req, &runner) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let artifact_id: i64 = req
        .param("artifact_id")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let wanted = declared_downloads(&pipeline, &job);
    let artifact = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        let art = db::ci_artifact_by_id(&conn, artifact_id)
            .ok()
            .flatten()
            .filter(|a| a.pipeline_id == pipeline.id);
        match art {
            Some(a) => {
                let producer = db::ci_job_by_id(&conn, a.job_id)
                    .ok()
                    .flatten()
                    .map(|j| j.name)
                    .unwrap_or_default();
                if wanted.contains(&producer) {
                    Some(a)
                } else {
                    None
                }
            }
            None => None,
        }
    };
    let Some(artifact) = artifact else {
        return api_err(404, "artifact not available for this job");
    };
    let path = hayatama::artifact_abs_path(
        &state.config.data_dir,
        artifact.pipeline_id,
        artifact.job_id,
        &artifact.name,
    );
    match std::fs::read(&path) {
        Ok(bytes) => Response::bytes(200, "application/octet-stream", bytes),
        Err(_) => api_err(404, "artifact file is gone (expired or removed)"),
    }
}

/// Pending-job overview: counts only,
/// across every project. Accepts a runner token (so a runner can
/// check before/while polling) or a site admin's user token.
pub async fn ci_pending(state: AppState, req: Request) -> Response {
    if runner_auth(&state, &req).is_err() {
        match crate::api::api_user(&state, &req) {
            Ok(user) if user.is_admin => {}
            Ok(_) => return api_err(403, "admin access required"),
            Err(resp) => return resp,
        }
    }
    let (total, by_project) = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        match db::count_pending_ci_jobs(&conn) {
            Ok(v) => v,
            Err(_) => return api_err(500, "db error"),
        }
    };
    let items: Vec<String> = by_project
        .iter()
        .map(|(pid, count)| {
            let key = {
                let conn = state.db.lock().unwrap();
                db::project_by_id(&conn, *pid)
                    .ok()
                    .flatten()
                    .map(|p| p.key)
                    .unwrap_or_default()
            };
            format!("{{\"project\":{},\"pending_jobs\":{}}}", jstr(&key), count)
        })
        .collect();
    api_json(
        200,
        format!(
            "{{\"pending_jobs\":{},\"by_project\":[{}]}}",
            total,
            items.join(",")
        ),
    )
}

// ---------------------------------------------------------------- user REST

fn pipeline_json(state: &AppState, p: &CiPipeline, with_jobs: bool) -> String {
    let (project_key, repo_name, actor_login) = {
        let conn = state.db.lock().unwrap();
        let key = db::project_by_id(&conn, p.project_id)
            .ok()
            .flatten()
            .map(|pr| pr.key)
            .unwrap_or_default();
        let repo = db::repo_by_id(&conn, p.repo_id)
            .ok()
            .flatten()
            .map(|r| r.name)
            .unwrap_or_default();
        let actor = db::user_by_id(&conn, p.actor_id)
            .ok()
            .flatten()
            .map(|u| u.login)
            .unwrap_or_default();
        (key, repo, actor)
    };
    let mut out = format!(
        "{{\"id\":{},\"number\":{},\"project_key\":{},\"repo_id\":{},\"repo\":{},\
         \"pr_id\":{},\"event\":{},\"ref\":{},\"sha\":{},\"status\":{},\"message\":{},\
         \"actor\":{},\"created_at\":{},\"started_at\":{},\"finished_at\":{}{}{}{}",
        p.id,
        p.number,
        jstr(&project_key),
        p.repo_id,
        jstr(&repo_name),
        p.pr_id,
        jstr(&p.event),
        jstr(&p.ref_name),
        jstr(&p.sha),
        jstr(&p.status),
        jstr(&p.message),
        jstr(&actor_login),
        p.created_at,
        p.started_at,
        p.finished_at,
        crate::web::iso_field("created_at", p.created_at),
        crate::web::iso_field("started_at", p.started_at),
        crate::web::iso_field("finished_at", p.finished_at),
    );
    if with_jobs {
        let conn = state.db.lock().unwrap();
        let jobs = db::list_ci_jobs(&conn, p.id).unwrap_or_default();
        let metas = db::ci_job_metas(&conn, p.id).unwrap_or_default();
        let items: Vec<String> = jobs
            .iter()
            .map(|j| {
                let meta = metas.get(&j.id);
                let def_name = meta
                    .map(|m| m.def_name.clone())
                    .unwrap_or_else(|| j.name.clone());
                let when_status = meta
                    .map(|m| m.when_status.clone())
                    .unwrap_or_else(|| "success".to_string());
                let matrix_items: Vec<String> = meta
                    .map(|m| {
                        m.matrix
                            .iter()
                            .map(|(k, v)| format!("{}:{}", jstr(k), jstr(v)))
                            .collect()
                    })
                    .unwrap_or_default();
                let dep_items: Vec<String> = meta
                    .map(|m| m.depends_on.iter().map(|d| jstr(d)).collect())
                    .unwrap_or_default();
                format!(
                    "{{\"id\":{},\"name\":{},\"def_name\":{},\"stage\":{},\"status\":{},\
                     \"allow_failure\":{},\"exit_code\":{},\"runner_id\":{},\
                     \"log_bytes\":{},\"matrix\":{{{}}},\"depends_on\":[{}],\
                     \"when_status\":{},\"started_at\":{},\"finished_at\":{}{}{}}}",
                    j.id,
                    jstr(&j.name),
                    jstr(&def_name),
                    jstr(&j.stage),
                    jstr(&j.status),
                    j.allow_failure,
                    j.exit_code,
                    j.runner_id,
                    j.log_bytes,
                    matrix_items.join(","),
                    dep_items.join(","),
                    jstr(&when_status),
                    j.started_at,
                    j.finished_at,
                    crate::web::iso_field("started_at", j.started_at),
                    crate::web::iso_field("finished_at", j.finished_at),
                )
            })
            .collect();
        out.push_str(&format!(",\"jobs\":[{}]", items.join(",")));
    }
    out.push('}');
    out
}

/// Load repo + project + the caller's role for the user REST
/// endpoints. `write` requires admin/developer.
fn load_repo_for_ci(
    state: &AppState,
    req: &Request,
    write: bool,
) -> Result<(db::User, db::Project, db::Repository, String), Response> {
    let user = crate::api::api_user(state, req)?;
    let repo_id: i64 = req
        .param("id")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| api_err(404, "repository not found"))?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let repo = db::repo_by_id(&conn, repo_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "repository not found"))?;
    let project = db::project_by_id(&conn, repo.project_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "project not found"))?;
    let role = db::member_role(&conn, project.id, &user)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "repository not found"))?;
    if write && role != "admin" && role != "developer" {
        return Err(api_err(403, "write access denied"));
    }
    Ok((user, project, repo, role))
}

pub async fn list_pipelines(state: AppState, req: Request) -> Response {
    let (_user, _project, repo, _role) = match load_repo_for_ci(&state, &req, false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let pipelines = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        db::list_ci_pipelines(&conn, repo.id, 100).unwrap_or_default()
    };
    let items: Vec<String> = pipelines
        .iter()
        .map(|p| pipeline_json(&state, p, false))
        .collect();
    api_json(200, format!("{{\"pipelines\":[{}]}}", items.join(",")))
}

/// Manual run: POST /api/v1/repos/:id/pipelines {"ref": "<branch>"}.
pub async fn create_pipeline(state: AppState, req: Request) -> Response {
    let (user, project, repo, _role) = match load_repo_for_ci(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).to_string();
    let ref_name = json_str_field(&body, "ref")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| repo.default_branch.clone());
    let disk = state.config.repos_dir.join(&repo.disk_path);
    let Some(sha) = crate::git_ops::branch_tip(&disk, &ref_name) else {
        return api_err(400, "unknown branch");
    };
    let (yaml, cfg) = match hayatama::read_config_at(&disk, &sha) {
        hayatama::ConfigRead::Missing => {
            return api_err(400, "no CI config at that commit");
        }
        hayatama::ConfigRead::Invalid(message) => {
            // Same surface as the automatic triggers: an error
            // pipeline the user can open from the list.
            let conn = match state.db.lock() {
                Ok(c) => c,
                Err(_) => return api_err(500, "db error"),
            };
            let yaml = crate::hayatama::read_config_blob(&disk, &sha)
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default();
            return match db::create_ci_pipeline(
                &conn, project.id, repo.id, 0, "manual", &ref_name, &sha, "error",
                &message, &yaml, user.id,
            ) {
                Ok(p) => api_json(201, pipeline_json(&state, &p, true)),
                Err(_) => api_err(500, "db error"),
            };
        }
        hayatama::ConfigRead::Ok(y, c) => (y, c),
    };
    match hayatama::create_pipeline_from_config(
        &state, &project, &repo, &disk, "manual", &ref_name, &sha, 0, user.id, &yaml, &cfg,
    ) {
        Some(p) => api_json(201, pipeline_json(&state, &p, true)),
        None => api_err(
            400,
            "no jobs match that branch (or an identical pipeline is already queued)",
        ),
    }
}

fn load_pipeline_for_ci(
    state: &AppState,
    req: &Request,
    write: bool,
) -> Result<(db::User, db::Project, db::Repository, CiPipeline), Response> {
    let user = crate::api::api_user(state, req)?;
    let pipeline_id: i64 = req
        .param("id")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| api_err(404, "pipeline not found"))?;
    let conn = state.db.lock().map_err(|_| api_err(500, "db error"))?;
    let pipeline = db::ci_pipeline_by_id(&conn, pipeline_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "pipeline not found"))?;
    let repo = db::repo_by_id(&conn, pipeline.repo_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "pipeline not found"))?;
    let project = db::project_by_id(&conn, repo.project_id)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "pipeline not found"))?;
    let role = db::member_role(&conn, project.id, &user)
        .map_err(|_| api_err(500, "db error"))?
        .ok_or_else(|| api_err(404, "pipeline not found"))?;
    if write && role != "admin" && role != "developer" {
        return Err(api_err(403, "write access denied"));
    }
    Ok((user, project, repo, pipeline))
}

/// Rerun: a NEW pipeline with the same commit/event/PR link; the
/// config is re-read from the commit (the stored snapshot is for
/// display and for the jobs of the original run only).
pub async fn rerun_pipeline(state: AppState, req: Request) -> Response {
    let (user, project, repo, orig) = match load_pipeline_for_ci(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let disk = state.config.repos_dir.join(&repo.disk_path);
    let (yaml, cfg) = match hayatama::read_config_at(&disk, &orig.sha) {
        hayatama::ConfigRead::Missing => {
            return api_err(400, "no CI config at that commit");
        }
        hayatama::ConfigRead::Invalid(message) => {
            let conn = match state.db.lock() {
                Ok(c) => c,
                Err(_) => return api_err(500, "db error"),
            };
            let yaml = crate::hayatama::read_config_blob(&disk, &orig.sha)
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default();
            return match db::create_ci_pipeline(
                &conn, project.id, repo.id, orig.pr_id, &orig.event, &orig.ref_name,
                &orig.sha, "error", &message, &yaml, user.id,
            ) {
                Ok(p) => api_json(201, pipeline_json(&state, &p, true)),
                Err(_) => api_err(500, "db error"),
            };
        }
        hayatama::ConfigRead::Ok(y, c) => (y, c),
    };
    match hayatama::create_pipeline_from_config(
        &state, &project, &repo, &disk, &orig.event, &orig.ref_name, &orig.sha, orig.pr_id,
        user.id, &yaml, &cfg,
    ) {
        Some(p) => api_json(201, pipeline_json(&state, &p, true)),
        None => api_err(
            400,
            "no jobs match that branch (or an identical pipeline is already queued)",
        ),
    }
}

pub async fn cancel_pipeline(state: AppState, req: Request) -> Response {
    let (_user, _project, _repo, pipeline) = match load_pipeline_for_ci(&state, &req, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(_) => return api_err(500, "db error"),
        };
        if db::cancel_ci_pipeline(&conn, pipeline.id).is_err() {
            return api_err(500, "db error");
        }
    }
    let fresh = {
        let conn = state.db.lock().unwrap();
        db::ci_pipeline_by_id(&conn, pipeline.id).ok().flatten()
    };
    match fresh {
        Some(p) => api_json(200, pipeline_json(&state, &p, true)),
        None => api_err(500, "db error"),
    }
}
