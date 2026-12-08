//! Releases UI + source-archive downloads (DESIGN.md 5.43).
//!
//! GitHub Releases equivalent: a release attaches a title,
//! Markdown notes and downloadable asset files to a git tag.
//! Drafts are visible only to project members with a write role
//! (admin / developer), on every surface (web list, detail, asset
//! download and the REST API alike).
//!
//! Source archives are produced by streaming `git archive`
//! straight into the response (the git_http.rs service pattern),
//! so even a large repository never buffers in memory or blocks
//! the server on a temporary file. Asset bytes live on disk under
//! `<data_dir>/release_assets/<release_id>/<asset_id>`; the rowid
//! file name means a stored file can never escape its directory,
//! whatever the display name says.

use kunitokotachi::{Request, Response};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

use crate::db::{self, Project, Release, ReleaseAsset, Repository, User};
use crate::futsunushi;
use crate::git_ops;
use crate::i18n;
use crate::markdown;
use crate::web::{self, esc, field, url_encode};
use crate::AppState;

/// Per-file asset size limit (the CI artifact limit, reused so
/// the whole product speaks one number).
pub const MAX_ASSET_BYTES: usize = 100 * 1024 * 1024;

/// On-disk location of one asset's bytes.
pub fn asset_abs_path(data_dir: &Path, release_id: i64, asset_id: i64) -> PathBuf {
    data_dir
        .join("release_assets")
        .join(release_id.to_string())
        .join(asset_id.to_string())
}

/// Remove a release's asset directory (release deletion paths).
pub fn remove_asset_dir(data_dir: &Path, release_id: i64) {
    let dir = data_dir.join("release_assets").join(release_id.to_string());
    let _ = std::fs::remove_dir_all(dir);
}

// ---------- shared creation core (web form + REST API) ----------

pub struct NewRelease {
    pub tag_name: String,
    pub name: String,
    pub body: String,
    pub draft: bool,
    pub prerelease: bool,
    /// Ref (branch name or SHA) a NEW tag is created at. Ignored
    /// when the tag already exists. Empty = the default branch.
    pub target_commitish: String,
}

#[derive(Debug)]
pub enum CreateReleaseError {
    /// A release already exists for this tag in this repository.
    Duplicate,
    /// The tag name is not a valid git ref component.
    InvalidTag,
    /// Neither the tag nor the target ref resolves to a commit.
    TargetMissing,
    Db,
}

/// Create a release, creating its git tag first when needed
/// (GitHub's behaviour: a release for a new tag creates the tag
/// at the target, defaulting to the default branch tip).
pub fn create_release(
    state: &AppState,
    repo: &Repository,
    disk: &Path,
    author_id: i64,
    input: &NewRelease,
) -> Result<Release, CreateReleaseError> {
    let tag = input.tag_name.trim();
    if !git_ops::valid_tag_name(tag) {
        return Err(CreateReleaseError::InvalidTag);
    }
    {
        let conn = state.db.lock().map_err(|_| CreateReleaseError::Db)?;
        if db::release_by_tag(&conn, repo.id, tag)
            .map_err(|_| CreateReleaseError::Db)?
            .is_some()
        {
            return Err(CreateReleaseError::Duplicate);
        }
    }
    if git_ops::tag_commit(disk, tag).is_none() {
        let target = if input.target_commitish.trim().is_empty() {
            repo.default_branch.as_str()
        } else {
            input.target_commitish.trim()
        };
        git_ops::create_tag(disk, tag, target)
            .map_err(|_| CreateReleaseError::TargetMissing)?;
    }
    let name = if input.name.trim().is_empty() {
        tag
    } else {
        input.name.trim()
    };
    let conn = state.db.lock().map_err(|_| CreateReleaseError::Db)?;
    db::create_release(
        &conn,
        repo.id,
        tag,
        name,
        &input.body,
        input.draft,
        input.prerelease,
        author_id,
    )
    .map_err(|e| {
        if e.to_string().contains("UNIQUE") {
            CreateReleaseError::Duplicate
        } else {
            CreateReleaseError::Db
        }
    })
}

/// Store one asset's bytes and its row. The row is created first
/// so its id names the file; a failed write removes the row
/// again, so the table never points at a missing file.
pub fn store_asset(
    state: &AppState,
    release_id: i64,
    name: &str,
    content_type: &str,
    bytes: &[u8],
) -> Result<ReleaseAsset, String> {
    let asset = {
        let conn = state.db.lock().map_err(|_| "db error".to_string())?;
        db::create_release_asset(&conn, release_id, name, bytes.len() as i64, content_type)
            .map_err(|_| "db error".to_string())?
    };
    let path = asset_abs_path(&state.config.data_dir, release_id, asset.id);
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            let conn = state.db.lock().unwrap();
            let _ = db::delete_release_asset(&conn, asset.id);
            return Err("could not store asset".to_string());
        }
    }
    if std::fs::write(&path, bytes).is_err() {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_release_asset(&conn, asset.id);
        return Err("could not store asset".to_string());
    }
    Ok(asset)
}

/// Whether this role may see drafts and manage releases.
pub fn can_write(role: &str) -> bool {
    role == "admin" || role == "developer"
}

/// Whether a release is visible to a caller with this role.
pub fn release_visible(release: &Release, role: &str) -> bool {
    !release.is_draft || can_write(role)
}

// ---------- source archives (git archive, streamed) ----------

/// Stream `git archive` for `sha` into the response. `format` is
/// "zip" or "tar.gz"; `prefix` is the top-level directory inside
/// the archive (GitHub's `<repo>-<ref>/`); `filename` is the
/// download name. git's stderr is drained in the background and
/// failures land in the server log with their reason (a silent git
/// is undiagnosable).
pub async fn archive_response(
    disk: &Path,
    sha: &str,
    format: &str,
    prefix: &str,
    filename: &str,
) -> Response {
    let (git_format, content_type) = if format == "tar.gz" {
        ("tar.gz", "application/gzip")
    } else {
        ("zip", "application/zip")
    };
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C")
        .arg(disk)
        .arg("archive")
        .arg(format!("--format={git_format}"))
        .arg(format!("--prefix={prefix}/"))
        .arg(sha)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return Response::text(500, "git spawn failed"),
    };
    let mut stderr = child.stderr.take().expect("stderr piped");
    let stdout = child.stdout.take().expect("stdout piped");
    let fail_ctx = format!("git archive {git_format} for {}", disk.display());
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        match child.wait().await {
            Ok(status) if status.success() => {}
            Ok(status) => {
                let detail = String::from_utf8_lossy(&buf).trim().to_string();
                eprintln!(
                    "okuninushi: {fail_ctx} failed ({status}): {}",
                    if detail.is_empty() {
                        "(no stderr output)"
                    } else {
                        &detail
                    }
                );
            }
            Err(e) => eprintln!("okuninushi: {fail_ctx}: git wait failed: {e}"),
        }
    });
    let safe_name: String = filename
        .chars()
        .filter(|c| *c != '"' && *c != '\\' && !c.is_control())
        .collect();
    Response::stream(stdout, None)
        .header("content-type", content_type)
        .header(
            "content-disposition",
            &format!("attachment; filename=\"{safe_name}\""),
        )
        .header("cache-control", "no-cache")
}

/// The archive download for a ref: resolves the ref to a commit
/// first (the SHA, never the raw ref, is what git archive sees),
/// then streams. Shared shape for the web and API handlers.
pub fn archive_names(repo_name: &str, refname: &str, format: &str) -> (String, String) {
    let base = format!(
        "{}-{}",
        git_ops::sanitize_filename_part(repo_name),
        git_ops::sanitize_filename_part(refname)
    );
    let ext = if format == "tar.gz" { "tar.gz" } else { "zip" };
    (base.clone(), format!("{base}.{ext}"))
}

// ---------- page context ----------

struct Ctx {
    user: User,
    project: Project,
    role: String,
    repo: Repository,
    disk: PathBuf,
    csrf: String,
}

fn load(state: &AppState, req: &Request) -> Result<Ctx, Response> {
    let user = web::require_user(state, &req.headers)?;
    let key = req.param("key").unwrap_or("").to_string();
    let repo_name = req.param("repo").unwrap_or("").to_string();
    let (project, role) = match web::load_project_for(state, &user, &key) {
        Some(pr) => pr,
        None => {
            return Err(web::moved_repo_response(state, req, &user, &key, &repo_name));
        }
    };
    let repo = {
        let conn = state.db.lock().unwrap();
        db::repo_by_name(&conn, project.id, &repo_name)
            .ok()
            .flatten()
    };
    let repo = match repo {
        Some(r) => r,
        None => {
            return Err(web::moved_repo_response(state, req, &user, &key, &repo_name));
        }
    };
    let disk = state.config.repos_dir.join(&repo.disk_path);
    Ok(Ctx {
        user,
        project,
        role,
        repo,
        disk,
        csrf: futsunushi::csrf_token(&req.headers),
    })
}

fn header(ctx: &Ctx, active: &str) -> String {
    let lang = &ctx.user.locale;
    format!(
        "<h1><a href=\"/{}\">{}</a> / <a href=\"/{}/{}\">{}</a></h1>{}",
        esc(&ctx.project.key),
        esc(&ctx.project.name),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        esc(&ctx.repo.name),
        web::repo_nav_html(
            lang,
            &ctx.project.key,
            &ctx.repo.name,
            &ctx.role,
            active,
            &ctx.repo.default_branch
        )
    )
}

fn repo_crumbs(ctx: &Ctx, tail: Vec<(String, String)>) -> String {
    let lang = &ctx.user.locale;
    let mut items = vec![(
        ctx.repo.name.clone(),
        format!("/{}/{}", ctx.project.key, ctx.repo.name),
    )];
    items.extend(tail);
    crate::web::project_crumbs(lang, &ctx.project, items)
}

fn err_page(ctx: &Ctx, status: u16, msg: &str) -> Response {
    let lang = &ctx.user.locale;
    let body = format!(
        "<h1>{}</h1><p class=\"err\" role=\"alert\">{}</p>",
        i18n::t(lang, "common.error"),
        esc(msg)
    );
    let title = i18n::t(lang, "common.error");
    let mut resp = web::page(&title, Some(&ctx.user), &ctx.csrf, &body);
    resp.status = status;
    resp
}

/// Canonical web URL of a release: by tag when the tag fits one
/// path segment, by id otherwise (the router percent-decodes the
/// whole path before splitting, so a '/' inside a tag can never
/// survive as a single segment).
pub fn release_url(key: &str, repo: &str, release: &Release) -> String {
    if release.tag_name.contains('/') {
        format!("/{key}/{repo}/releases/id/{}", release.id)
    } else {
        format!(
            "/{key}/{repo}/releases/{}",
            url_encode(&release.tag_name, false)
        )
    }
}

fn fmt_size(size: i64) -> String {
    if size < 1024 {
        format!("{size} B")
    } else if size < 1024 * 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else if size < 1024 * 1024 * 1024 {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", size as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn badges(lang: &str, release: &Release) -> String {
    let mut out = String::new();
    if release.is_draft {
        out.push_str(&format!(
            " <span class=\"badge draft\">{}</span>",
            esc(&i18n::t(lang, "releases.badge.draft"))
        ));
    }
    if release.is_prerelease {
        out.push_str(&format!(
            " <span class=\"badge prerelease\">{}</span>",
            esc(&i18n::t(lang, "releases.badge.prerelease"))
        ));
    }
    out
}

// ---------- archive download (web) ----------

/// GET /:key/:repo/archive?ref=<ref>&format=zip|tar.gz — the
/// "Download ZIP" of the code browser. Any ref the browser
/// accepts (branch, tag, SHA) works; the ref defaults to the
/// default branch.
pub async fn archive_download(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let refname = req
        .query_get("ref")
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| ctx.repo.default_branch.clone());
    let format = if req.query_get("format") == Some("tar.gz") {
        "tar.gz"
    } else {
        "zip"
    };
    let sha = match git_ops::resolve_commit(&ctx.disk, &refname) {
        Some(s) => s,
        None => return web::not_found(),
    };
    let (prefix, filename) = archive_names(&ctx.repo.name, &refname, format);
    archive_response(&ctx.disk, &sha, format, &prefix, &filename).await
}

// ---------- list ----------

pub async fn releases_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let (releases, assets_by_release) = {
        let conn = state.db.lock().unwrap();
        let rels = db::list_releases(&conn, ctx.repo.id).unwrap_or_default();
        let mut counts: HashMap<i64, Vec<ReleaseAsset>> = HashMap::new();
        for r in &rels {
            counts.insert(r.id, db::list_release_assets(&conn, r.id).unwrap_or_default());
        }
        (rels, counts)
    };
    let mut rows = String::new();
    for r in releases.iter().filter(|r| release_visible(r, &ctx.role)) {
        let url = release_url(&ctx.project.key, &ctx.repo.name, r);
        let assets = assets_by_release.get(&r.id).cloned().unwrap_or_default();
        let downloads: i64 = assets.iter().map(|a| a.download_count).sum();
        let date = if r.is_draft {
            web::fmt_ts(r.created_at)
        } else {
            web::fmt_ts(r.published_at)
        };
        rows.push_str(&format!(
            "<tr><td><a href=\"{}\">{}</a>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&url),
            esc(&r.tag_name),
            badges(lang, r),
            esc(&r.name),
            esc(&date),
            assets.len(),
            downloads,
        ));
    }
    if rows.is_empty() {
        rows = format!(
            "<tr><td colspan=\"5\" class=\"empty-cell\">{}</td></tr>",
            i18n::t(lang, "releases.empty")
        );
    }
    let new_btn = if can_write(&ctx.role) {
        format!(
            "<p><a class=\"btn-primary\" href=\"/{}/{}/releases/new\">{}</a></p>",
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            esc(&i18n::t(lang, "releases.new"))
        )
    } else {
        String::new()
    };
    let crumbs = repo_crumbs(
        &ctx,
        vec![(
            i18n::t(lang, "repo.releases"),
            format!("/{}/{}/releases", ctx.project.key, ctx.repo.name),
        )],
    );
    let sidebar = web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}{}<h2>{}</h2>{}<div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr>{}</table></div>",
        crumbs,
        header(&ctx, "releases"),
        new_btn,
        i18n::t(lang, "releases.heading"),
        "",
        i18n::t(lang, "releases.col.tag"),
        i18n::t(lang, "releases.col.title"),
        i18n::t(lang, "releases.col.date"),
        i18n::t(lang, "releases.col.assets"),
        i18n::t(lang, "releases.col.downloads"),
        rows
    );
    let title = i18n::t(lang, "releases.title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

// ---------- create form ----------

pub async fn release_new_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let lang = &ctx.user.locale;
    let tags = git_ops::list_tags(&ctx.disk);
    let mut tag_opts = String::new();
    for t in &tags {
        tag_opts.push_str(&format!("<option value=\"{}\">{}</option>", esc(t), esc(t)));
    }
    let branches = git_ops::list_branches(&ctx.disk);
    let mut branch_opts = String::new();
    for b in &branches {
        let sel = if *b == ctx.repo.default_branch {
            " selected"
        } else {
            ""
        };
        branch_opts.push_str(&format!(
            "<option value=\"{}\"{sel}>{}</option>",
            esc(b),
            esc(b)
        ));
    }
    let crumbs = repo_crumbs(
        &ctx,
        vec![
            (
                i18n::t(lang, "repo.releases"),
                format!("/{}/{}/releases", ctx.project.key, ctx.repo.name),
            ),
            (
                i18n::t(lang, "releases.new.title"),
                format!("/{}/{}/releases/new", ctx.project.key, ctx.repo.name),
            ),
        ],
    );
    let sidebar = web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}<h2>{}</h2>\
         <form method=\"post\" action=\"/{}/{}/releases\" class=\"form-grid\">{}\
         <label>{}<select name=\"tag_existing\"><option value=\"\">{}</option>{}</select></label>\
         <label>{}<input type=\"text\" name=\"tag_new\" placeholder=\"v1.0.0\"></label>\
         <label>{}<select name=\"target\">{}</select></label>\
         <label>{}<input type=\"text\" name=\"name\"></label>\
         <label>{}<textarea name=\"body\" rows=\"10\"></textarea></label>\
         <label class=\"check\"><input type=\"checkbox\" name=\"draft\" value=\"1\"> {}</label>\
         <label class=\"check\"><input type=\"checkbox\" name=\"prerelease\" value=\"1\"> {}</label>\
         <p><button type=\"submit\" class=\"btn-primary\">{}</button></p></form>",
        crumbs,
        header(&ctx, "releases"),
        i18n::t(lang, "releases.new.title"),
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        web::csrf_field(&ctx.csrf),
        i18n::t(lang, "releases.form.tag_existing"),
        i18n::t(lang, "releases.form.tag_existing_none"),
        tag_opts,
        i18n::t(lang, "releases.form.tag_new"),
        i18n::t(lang, "releases.form.target"),
        branch_opts,
        i18n::t(lang, "releases.form.name"),
        i18n::t(lang, "releases.form.body"),
        i18n::t(lang, "releases.form.draft"),
        i18n::t(lang, "releases.form.prerelease"),
        i18n::t(lang, "releases.create"),
    );
    let title = i18n::t(lang, "releases.new.title");
    web::page_project(&title, Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

pub async fn release_create_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let lang = &ctx.user.locale;
    let new_tag = field(&form, "tag_new").trim().to_string();
    let tag = if !new_tag.is_empty() {
        new_tag
    } else {
        field(&form, "tag_existing").trim().to_string()
    };
    if tag.is_empty() {
        return err_page(&ctx, 400, &i18n::t(lang, "releases.error.tag_required"));
    }
    let input = NewRelease {
        tag_name: tag,
        name: field(&form, "name"),
        body: field(&form, "body"),
        draft: field(&form, "draft") == "1",
        prerelease: field(&form, "prerelease") == "1",
        target_commitish: field(&form, "target"),
    };
    match create_release(&state, &ctx.repo, &ctx.disk, ctx.user.id, &input) {
        Ok(release) => web::redirect(&release_url(&ctx.project.key, &ctx.repo.name, &release)),
        Err(CreateReleaseError::Duplicate) => {
            err_page(&ctx, 400, &i18n::t(lang, "releases.error.duplicate"))
        }
        Err(CreateReleaseError::InvalidTag) => {
            err_page(&ctx, 400, &i18n::t(lang, "releases.error.invalid_tag"))
        }
        Err(CreateReleaseError::TargetMissing) => {
            err_page(&ctx, 400, &i18n::t(lang, "releases.error.target_missing"))
        }
        Err(CreateReleaseError::Db) => {
            err_page(&ctx, 500, &i18n::t(lang, "releases.error.create_failed"))
        }
    }
}

// ---------- detail ----------

fn load_release(
    state: &AppState,
    ctx: &Ctx,
    req: &Request,
    by_id: bool,
) -> Result<Release, Response> {
    let conn = state.db.lock().unwrap();
    let found = if by_id {
        let id: i64 = req
            .param("rid")
            .unwrap_or("")
            .parse()
            .map_err(|_| web::not_found())?;
        db::release_by_id(&conn, id).ok().flatten()
    } else {
        let tag = req.param("tag").unwrap_or("").to_string();
        db::release_by_tag(&conn, ctx.repo.id, &tag).ok().flatten()
    };
    match found {
        Some(r) if r.repo_id == ctx.repo.id && release_visible(&r, &ctx.role) => Ok(r),
        _ => Err(web::not_found()),
    }
}

pub async fn release_detail_by_tag(state: AppState, req: Request) -> Response {
    detail_inner(state, req, false).await
}

pub async fn release_detail_by_id(state: AppState, req: Request) -> Response {
    detail_inner(state, req, true).await
}

async fn detail_inner(state: AppState, req: Request, by_id: bool) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let release = match load_release(&state, &ctx, &req, by_id) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let (assets, author_label) = {
        let conn = state.db.lock().unwrap();
        let assets = db::list_release_assets(&conn, release.id).unwrap_or_default();
        let author = db::user_by_id(&conn, release.author_id)
            .ok()
            .flatten()
            .map(|u| web::user_label_text(&u.display_name, &u.login))
            .unwrap_or_default();
        (assets, author)
    };
    let mut asset_rows = String::new();
    for a in &assets {
        asset_rows.push_str(&format!(
            "<tr><td><a href=\"/{}/{}/releases/{}/assets/{}\">{}</a></td><td>{}</td><td>{}</td></tr>",
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            release.id,
            a.id,
            esc(&a.name),
            fmt_size(a.size),
            a.download_count,
        ));
    }
    if asset_rows.is_empty() {
        asset_rows = format!(
            "<tr><td colspan=\"3\" class=\"empty-cell\">{}</td></tr>",
            i18n::t(lang, "releases.no_assets")
        );
    }
    let zip_url = format!(
        "/{}/{}/archive?ref={}&format=zip",
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        url_encode(&release.tag_name, false)
    );
    let tgz_url = format!(
        "/{}/{}/archive?ref={}&format=tar.gz",
        esc(&ctx.project.key),
        esc(&ctx.repo.name),
        url_encode(&release.tag_name, false)
    );
    let source_row = format!(
        "<tr><td><a href=\"{zip_url}\">{}-{}.zip</a></td><td colspan=\"2\"></td></tr>\
         <tr><td><a href=\"{tgz_url}\">{}-{}.tar.gz</a></td><td colspan=\"2\"></td></tr>",
        esc(&ctx.repo.name),
        esc(&git_ops::sanitize_filename_part(&release.tag_name)),
        esc(&ctx.repo.name),
        esc(&git_ops::sanitize_filename_part(&release.tag_name)),
    );
    let notes_html = {
        let conn = state.db.lock().unwrap();
        let lctx = link_ctx(&conn, &ctx.project);
        markdown::render_markdown_linked(&release.body, &lctx)
    };
    let published_line = if release.is_draft {
        format!(
            "<p class=\"muted\">{} · {}</p>",
            esc(&author_label),
            esc(&web::fmt_ts(release.created_at))
        )
    } else {
        format!(
            "<p class=\"muted\">{} · {}</p>",
            esc(&author_label),
            esc(&web::fmt_ts(release.published_at))
        )
    };
    // Writer actions: asset upload, publish (drafts), delete.
    let mut actions = String::new();
    if can_write(&ctx.role) {
        actions.push_str(&format!(
            "<h3>{}</h3><form method=\"post\" enctype=\"multipart/form-data\" \
             action=\"/{}/{}/releases/{}/assets\">{}\
             <input type=\"file\" name=\"file\"> \
             <button type=\"submit\">{}</button></form>",
            i18n::t(lang, "releases.upload"),
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            release.id,
            web::csrf_field(&ctx.csrf),
            i18n::t(lang, "releases.upload"),
        ));
        if release.is_draft {
            actions.push_str(&format!(
                "<form method=\"post\" action=\"/{}/{}/releases/{}/publish\">{}\
                 <button type=\"submit\" class=\"btn-primary\">{}</button></form>",
                esc(&ctx.project.key),
                esc(&ctx.repo.name),
                release.id,
                web::csrf_field(&ctx.csrf),
                i18n::t(lang, "releases.publish"),
            ));
        }
        actions.push_str(&format!(
            "<form method=\"post\" action=\"/{}/{}/releases/{}/delete\">{}\
             <button type=\"submit\" class=\"btn-danger\">{}</button></form>",
            esc(&ctx.project.key),
            esc(&ctx.repo.name),
            release.id,
            web::csrf_field(&ctx.csrf),
            i18n::t(lang, "releases.delete"),
        ));
    }
    let crumbs = repo_crumbs(
        &ctx,
        vec![
            (
                i18n::t(lang, "repo.releases"),
                format!("/{}/{}/releases", ctx.project.key, ctx.repo.name),
            ),
            (
                release.tag_name.clone(),
                release_url(&ctx.project.key, &ctx.repo.name, &release),
            ),
        ],
    );
    let sidebar = web::project_sidebar(&state, lang, &ctx.project, &ctx.role, "repos");
    let body = format!(
        "{}{}<h2>{}{}</h2>{}<section class=\"readme\"><div class=\"readme-body\">{}</div></section>\
         <h3>{}</h3><div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{}</th><th>{}</th><th>{}</th></tr>{}{}</table></div>{}",
        crumbs,
        header(&ctx, "releases"),
        esc(&release.name),
        badges(lang, &release),
        published_line,
        notes_html,
        i18n::t(lang, "releases.assets"),
        i18n::t(lang, "releases.col.asset"),
        i18n::t(lang, "releases.col.size"),
        i18n::t(lang, "releases.col.downloads"),
        asset_rows,
        source_row,
        actions,
    );
    web::page_project(&release.name.clone(), Some(&ctx.user), &ctx.csrf, &body, sidebar)
}

/// Link context for rendering release notes (same as PR bodies).
fn link_ctx(conn: &db::Connection, project: &Project) -> markdown::LinkCtx {
    let wiki_titles = db::list_wiki_pages(conn, project.id)
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.title)
        .collect();
    let issue_numbers = db::all_issues(conn, project.id)
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.number)
        .collect();
    markdown::LinkCtx {
        project_key: project.key.clone(),
        wiki_titles,
        issue_numbers,
        page_title: None,
        attachments: HashMap::new(),
    }
}

// ---------- writer actions (publish / delete / asset upload) ----------

fn load_release_by_rid(
    state: &AppState,
    ctx: &Ctx,
    req: &Request,
) -> Result<Release, Response> {
    let id: i64 = req
        .param("rid")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    match db::release_by_id(&conn, id).ok().flatten() {
        Some(r) if r.repo_id == ctx.repo.id => Ok(r),
        _ => Err(web::not_found()),
    }
}

pub async fn release_publish_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let release = match load_release_by_rid(&state, &ctx, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::update_release(
            &conn,
            release.id,
            &release.tag_name,
            &release.name,
            &release.body,
            false,
            release.is_prerelease,
        );
    }
    web::redirect(&release_url(&ctx.project.key, &ctx.repo.name, &release))
}

pub async fn release_delete_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let form = req.form();
    if !futsunushi::csrf_valid(&req.headers, &field(&form, "csrf_token")) {
        return web::forbidden();
    }
    let release = match load_release_by_rid(&state, &ctx, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_release(&conn, release.id);
    }
    remove_asset_dir(&state.config.data_dir, release.id);
    web::redirect(&format!(
        "/{}/{}/releases",
        esc(&ctx.project.key),
        esc(&ctx.repo.name)
    ))
}

// ---------- asset upload (web, multipart) ----------

struct Part {
    name: String,
    filename: Option<String>,
    data: Vec<u8>,
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || from > haystack.len() - needle.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Minimal multipart/form-data parser (same shape as the wiki
/// attachment parser): text fields plus one file part.
fn parse_multipart(body: &[u8], content_type: &str) -> Option<Vec<Part>> {
    let boundary = content_type.split(';').find_map(|seg| {
        let seg = seg.trim();
        seg.strip_prefix("boundary=")
            .map(|b| b.trim().trim_matches('"').to_string())
    })?;
    if boundary.is_empty() {
        return None;
    }
    let delim = format!("--{boundary}").into_bytes();
    let mut needle = Vec::with_capacity(delim.len() + 2);
    needle.extend_from_slice(b"\r\n");
    needle.extend_from_slice(&delim);
    let mut pos = find_subslice(body, &delim, 0)?;
    let mut parts = Vec::new();
    loop {
        let after = pos + delim.len();
        if body.get(after..after + 2) == Some(b"--") {
            break;
        }
        if body.get(after..after + 2) != Some(b"\r\n") {
            return None;
        }
        let hdr_start = after + 2;
        let hdr_end = find_subslice(body, b"\r\n\r\n", hdr_start)?;
        let headers = String::from_utf8_lossy(&body[hdr_start..hdr_end]).to_string();
        let data_start = hdr_end + 4;
        let data_end = find_subslice(body, &needle, data_start)?;
        let mut name = String::new();
        let mut filename = None;
        for line in headers.lines() {
            if line.to_ascii_lowercase().starts_with("content-disposition:") {
                for seg in line.split(';') {
                    let seg = seg.trim();
                    if let Some(v) = seg.strip_prefix("name=\"") {
                        name = v.trim_end_matches('"').to_string();
                    } else if let Some(v) = seg.strip_prefix("filename=\"") {
                        filename = Some(v.trim_end_matches('"').to_string());
                    }
                }
            }
        }
        parts.push(Part {
            name,
            filename,
            data: body[data_start..data_end].to_vec(),
        });
        pos = data_end + 2;
    }
    Some(parts)
}

/// A safe display name for an uploaded asset: basename only,
/// control characters stripped. The stored file never uses this
/// name (it uses the rowid), so this is purely presentational.
pub fn sanitize_asset_name(orig: &str) -> String {
    let base = orig.rsplit(['/', '\\']).next().unwrap_or("file");
    let out: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '"')
        .collect();
    let out = out.trim().to_string();
    if out.is_empty() {
        "file".to_string()
    } else {
        out.chars().take(200).collect()
    }
}

pub async fn release_asset_upload_submit(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let release = match load_release_by_rid(&state, &ctx, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let lang = &ctx.user.locale;
    let content_type = req.headers.get("content-type").unwrap_or("").to_string();
    let parts = match parse_multipart(req.body(), &content_type) {
        Some(p) => p,
        None => {
            return err_page(&ctx, 400, &i18n::t(lang, "releases.error.upload_bad_format"));
        }
    };
    let csrf_ok = parts
        .iter()
        .find(|p| p.name == "csrf_token")
        .map(|p| futsunushi::csrf_valid(&req.headers, &String::from_utf8_lossy(&p.data)))
        .unwrap_or(false);
    if !csrf_ok {
        return web::forbidden();
    }
    let file = parts.iter().find(|p| p.name == "file" && p.filename.is_some());
    let file = match file {
        Some(f) if !f.data.is_empty() => f,
        _ => {
            return err_page(&ctx, 400, &i18n::t(lang, "releases.error.upload_no_file"));
        }
    };
    if file.data.len() > MAX_ASSET_BYTES {
        return err_page(&ctx, 413, &i18n::t(lang, "releases.error.upload_too_large"));
    }
    let name = sanitize_asset_name(file.filename.as_deref().unwrap_or("file"));
    match store_asset(&state, release.id, &name, "application/octet-stream", &file.data) {
        Ok(_) => web::redirect(&release_url(&ctx.project.key, &ctx.repo.name, &release)),
        Err(_) => err_page(&ctx, 500, &i18n::t(lang, "releases.error.upload_failed")),
    }
}

// ---------- asset download (web) ----------

pub async fn release_asset_download(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let release = match load_release_by_rid(&state, &ctx, &req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if !release_visible(&release, &ctx.role) {
        return web::not_found();
    }
    let asset_id: i64 = match req.param("aid").unwrap_or("").parse() {
        Ok(v) => v,
        Err(_) => return web::not_found(),
    };
    let asset = {
        let conn = state.db.lock().unwrap();
        db::release_asset_by_id(&conn, asset_id)
            .ok()
            .flatten()
            .filter(|a| a.release_id == release.id)
    };
    let Some(asset) = asset else {
        return web::not_found();
    };
    serve_asset(&state, &asset).await
}

/// Stream one asset's bytes and count the download. Shared with
/// the REST API handler.
pub async fn serve_asset(state: &AppState, asset: &ReleaseAsset) -> Response {
    let path = asset_abs_path(&state.config.data_dir, asset.release_id, asset.id);
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return web::not_found(),
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::increment_asset_downloads(&conn, asset.id);
    }
    let safe: String = asset
        .name
        .chars()
        .filter(|c| *c != '"' && *c != '\\' && !c.is_control())
        .collect();
    Response::stream(file, Some(asset.size as u64))
        .header("content-type", "application/octet-stream")
        .header(
            "content-disposition",
            &format!("attachment; filename=\"{safe}\""),
        )
}
