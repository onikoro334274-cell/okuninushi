//! `okuninushi export <project-key> --out <dir>`: write one project
//! in the migration intermediate format that mikazuchi-import reads
//! (docs/migration.md, "中間形式"). The export is the mirror image of
//! an import: manifest.json + users.json + mapping.json at the root,
//! projects/<key>/*.json for the project payload, and a bare git
//! mirror of every repository under repos/<name>.git.
//!
//! Field choices were verified against mikazuchi-import's reader
//! (mikazuchi/src/bin/mikazuchi-import.rs), not guessed:
//! - issue `priority` is the Japanese label (低/中/高/緊急): the
//!   importer's priority map keys on the source *name*.
//! - a journal whose comment is empty exports as kind "detail"
//!   (the importer stores comment=None for those, which is exactly
//!   the tombstoned-note shape: comment NULL, record in details).
//! - PR status "open" is written as "opened" (the importer maps
//!   opened->open, merged->merged, closed->closed).
//! - PR comment `kind` passes the stored value through
//!   ("comment" | "approve" | "request_changes"): the importer
//!   keeps approve / request_changes and folds everything else to
//!   "comment". Line-comment anchors (path/line) have no field in
//!   the intermediate format and are dropped.
//! - KB article versions carry their body in `content` (never
//!   `summary`): the importer joins summary + "\n\n" + content when
//!   both are present, so content-only reproduces the body exactly.
//! - mapping.json is an identity mapping for this instance's
//!   trackers / statuses / roles / activities plus the priority
//!   numbers. Without it the importer's defaults would, e.g., fold
//!   the role "admin" (not a default key) down to "developer".

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::db;
use crate::ukemochi::{lock_state, LockState};
use crate::{web, AppState, Config};

const USAGE: &str = "usage: okuninushi export <project-key> --out <dir>";

// ---------- JSON writing (hand-rolled; serde stays out of the tree) ----------

fn esc_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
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
    out
}

fn jstr(s: &str) -> String {
    format!("\"{}\"", esc_json(s))
}

fn jopt_str(v: &Option<String>) -> String {
    match v {
        Some(s) => jstr(s),
        None => "null".to_string(),
    }
}

fn jopt_i64(v: &Option<i64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    }
}

fn jopt_f64(v: &Option<f64>) -> String {
    match v {
        Some(n) => format!("{n}"),
        None => "null".to_string(),
    }
}

/// `"key": value` pair fragment for hand-built objects.
fn kv(key: &str, value: String) -> String {
    format!("{}: {}", jstr(key), value)
}

fn obj(pairs: Vec<String>) -> String {
    format!("{{{}}}", pairs.join(", "))
}

fn arr(items: Vec<String>) -> String {
    format!("[{}]", items.join(", "))
}

// ---------- user references ----------

/// Every user the export mentions, keyed by id. users.json is built
/// from this book, and every embedded reference is rendered from it,
/// so the two can never disagree.
struct UserBook {
    users: BTreeMap<i64, db::User>,
}

impl UserBook {
    fn new() -> UserBook {
        UserBook { users: BTreeMap::new() }
    }

    fn add(&mut self, conn: &db::Connection, user_id: i64) {
        if user_id <= 0 || self.users.contains_key(&user_id) {
            return;
        }
        if let Ok(Some(user)) = db::user_by_id(conn, user_id) {
            self.users.insert(user_id, user);
        }
    }

    /// `{id, login, name}` — the reference shape the importer
    /// resolves (no email: the users table has no email column).
    fn reference(&self, user_id: i64) -> String {
        match self.users.get(&user_id) {
            Some(u) => obj(vec![
                kv("id", u.id.to_string()),
                kv("login", jstr(&u.login)),
                kv("name", jstr(&u.display_name)),
            ]),
            None => obj(vec![
                kv("id", user_id.to_string()),
                kv("login", jstr(&format!("user-{user_id}"))),
                kv("name", jstr(&format!("user-{user_id}"))),
            ]),
        }
    }

    fn users_json(&self) -> String {
        arr(self
            .users
            .values()
            .map(|u| {
                obj(vec![
                    kv("id", u.id.to_string()),
                    kv("login", jstr(&u.login)),
                    kv("name", jstr(&u.display_name)),
                ])
            })
            .collect())
    }
}

fn write_file(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
}

pub fn run_cli(args: &[String], config: &Config) -> Result<(), String> {
    // ---- arguments ---------------------------------------------------
    let mut positional: Vec<String> = Vec::new();
    let mut out_dir: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--out" => {
                let dir = it.next().ok_or_else(|| USAGE.to_string())?;
                out_dir = Some(PathBuf::from(dir));
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => positional.push(other.to_string()),
        }
    }
    if positional.len() != 1 {
        return Err(USAGE.to_string());
    }
    let key = positional[0].clone();
    let out_dir = out_dir.ok_or_else(|| USAGE.to_string())?;

    // ---- the server must be stopped (same rule as backup restore) ----
    match lock_state(&config.data_dir) {
        LockState::Live(pid) => {
            return Err(format!(
                "a server (pid {pid}) appears to be running on data directory {}; \
                 stop it before running `export`",
                config.data_dir.display()
            ));
        }
        LockState::Unverifiable => {
            return Err(format!(
                "data directory {} has a lock file whose owner cannot be verified \
                 as stopped; if no server is running on it, remove the lock file and retry",
                config.data_dir.display()
            ));
        }
        LockState::Absent | LockState::Stale => {}
    }

    let state = AppState::new(config.clone())?;
    let conn = state.db.lock().unwrap();
    let project = db::project_by_key(&conn, &key)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("project '{key}' not found"))?;
    let pid = project.id;
    let project_created = db::project_created_at(&conn, pid).map_err(|e| e.to_string())?;

    let repos = db::repos_for_project(&conn, pid).map_err(|e| e.to_string())?;
    let members = db::members_with_ids(&conn, pid).map_err(|e| e.to_string())?;
    let issues = db::all_issues(&conn, pid).map_err(|e| e.to_string())?;
    let wiki_pages = db::list_wiki_pages(&conn, pid).map_err(|e| e.to_string())?;
    let kb_categories = db::list_kb_categories(&conn, pid).map_err(|e| e.to_string())?;
    let kb_articles = db::list_kb_articles(&conn, pid).map_err(|e| e.to_string())?;
    let trackers = db::list_trackers(&conn).map_err(|e| e.to_string())?;
    let statuses = db::list_statuses(&conn).map_err(|e| e.to_string())?;
    let activities = db::project_time_activities(&conn, pid).map_err(|e| e.to_string())?;

    // Pull requests: only the first repository's are exported into
    // pulls.json (the importer attaches pulls to the one repository
    // a project.json names). The other repositories are still
    // mirrored below, but their PRs are not part of the format.
    let first_repo = repos.first().cloned();
    let pulls = match &first_repo {
        Some(repo) => db::list_pull_requests(&conn, repo.id, Some("all"))
            .map_err(|e| e.to_string())?,
        None => Vec::new(),
    };

    // ---- collect every referenced user --------------------------------
    let mut book = UserBook::new();
    book.add(&conn, project.owner_id);
    for (uid, ..) in &members {
        book.add(&conn, *uid);
    }
    let mut issue_rows: Vec<String> = Vec::new();
    let mut n_journals = 0usize;
    let mut n_time_entries = 0usize;
    let issue_by_id: HashMap<i64, &db::Issue> =
        issues.iter().map(|i| (i.id, i)).collect();
    for issue in &issues {
        book.add(&conn, issue.author_id);
        if let Some(a) = issue.assignee_id {
            book.add(&conn, a);
        }
        let mut journals = db::list_journals(&conn, issue.id).map_err(|e| e.to_string())?;
        journals.sort_by_key(|j| (j.created_at, j.id));
        for j in &journals {
            book.add(&conn, j.user_id);
        }
        let time_entries =
            db::list_time_entries(&conn, issue.id).map_err(|e| e.to_string())?;
        for t in &time_entries {
            book.add(&conn, t.user_id);
        }
        n_journals += journals.len();
        n_time_entries += time_entries.len();

        let tracker_name = db::tracker_by_id(&conn, issue.tracker_id)
            .map_err(|e| e.to_string())?
            .map(|t| t.name)
            .unwrap_or_default();
        let (status_name, status_closed) = match db::status_by_id(&conn, issue.status_id)
            .map_err(|e| e.to_string())?
        {
            Some(s) => (s.name, s.is_closed),
            None => (String::new(), false),
        };
        let parent_number = issue
            .parent_issue_id
            .and_then(|parent_id| issue_by_id.get(&parent_id).map(|p| p.number));

        let journal_json = journals
            .iter()
            .map(|j| {
                let comment_text = j.comment.clone().unwrap_or_default();
                let (kind, comment_json) = if comment_text.trim().is_empty() {
                    // No note text: a pure field-change record — or a
                    // tombstoned note, whose record line lives in
                    // details. Both import as comment=None.
                    ("detail", "null".to_string())
                } else {
                    ("comment", jstr(&comment_text))
                };
                obj(vec![
                    kv("kind", jstr(kind)),
                    kv("user", book.reference(j.user_id)),
                    kv("comment", comment_json),
                    kv("details", jstr(&j.details)),
                    kv("created_at", jstr(&web::fmt_iso(j.created_at))),
                ])
            })
            .collect();
        let time_json = time_entries
            .iter()
            .map(|t| {
                obj(vec![
                    kv("user", book.reference(t.user_id)),
                    kv("spent_on", jstr(&t.spent_on)),
                    kv("hours", format!("{}", t.hours)),
                    kv("activity", jstr(&t.activity)),
                    kv("comment", jstr(&t.comment)),
                    kv("created_at", jstr(&web::fmt_iso(t.created_at))),
                ])
            })
            .collect();

        issue_rows.push(obj(vec![
            kv("number", issue.number.to_string()),
            kv("subject", jstr(&issue.subject)),
            kv("description", jstr(&issue.description)),
            kv("tracker", jstr(&tracker_name)),
            kv(
                "status",
                obj(vec![
                    kv("name", jstr(&status_name)),
                    kv("closed", status_closed.to_string()),
                ]),
            ),
            kv("priority", jstr(db::priority_label(issue.priority))),
            kv("labels", "[]".to_string()),
            kv("author", book.reference(issue.author_id)),
            kv(
                "assignee",
                match issue.assignee_id {
                    Some(a) => book.reference(a),
                    None => "null".to_string(),
                },
            ),
            kv("parent_number", jopt_i64(&parent_number)),
            kv("start_date", jopt_str(&issue.start_date)),
            kv("due_date", jopt_str(&issue.due_date)),
            kv("estimated_hours", jopt_f64(&issue.estimated_hours)),
            kv("done_ratio", issue.done_ratio.to_string()),
            kv("created_at", jstr(&web::fmt_iso(issue.created_at))),
            kv("updated_at", jstr(&web::fmt_iso(issue.updated_at))),
            kv("journals", arr(journal_json)),
            kv("time_entries", arr(time_json)),
        ]));
    }

    // ---- wiki -----------------------------------------------------------
    let wiki_title_by_id: HashMap<i64, String> =
        wiki_pages.iter().map(|p| (p.id, p.title.clone())).collect();
    let mut wiki_rows: Vec<String> = Vec::new();
    for page in &wiki_pages {
        let mut versions =
            db::list_wiki_versions(&conn, page.id).map_err(|e| e.to_string())?;
        versions.sort_by_key(|v| v.version);
        for v in &versions {
            book.add(&conn, v.author_id);
        }
        let version_json = versions
            .iter()
            .map(|v| {
                obj(vec![
                    kv("version", v.version.to_string()),
                    kv("body", jstr(&v.body)),
                    kv("author", book.reference(v.author_id)),
                    kv("comment", jstr(&v.comment)),
                    kv("created_at", jstr(&web::fmt_iso(v.created_at))),
                ])
            })
            .collect();
        wiki_rows.push(obj(vec![
            kv("title", jstr(&page.title)),
            kv(
                "parent_title",
                jopt_str(&page.parent_id.and_then(|id| wiki_title_by_id.get(&id).cloned())),
            ),
            kv("versions", arr(version_json)),
        ]));
    }

    // ---- pull requests (first repository only) ---------------------------
    let mut pull_rows: Vec<String> = Vec::new();
    let mut sorted_pulls = pulls.clone();
    sorted_pulls.sort_by_key(|p| p.number);
    for pr in &sorted_pulls {
        book.add(&conn, pr.author_id);
        if let Some(m) = pr.merged_by {
            book.add(&conn, m);
        }
        let mut comments =
            db::list_pr_comments(&conn, pr.id).map_err(|e| e.to_string())?;
        comments.sort_by_key(|c| c.id);
        for c in &comments {
            book.add(&conn, c.user_id);
        }
        let comment_json = comments
            .iter()
            .map(|c| {
                obj(vec![
                    kv("user", book.reference(c.user_id)),
                    kv("body", jstr(&c.body)),
                    // The stored values ("comment" | "approve" |
                    // "request_changes") are exactly what the
                    // importer understands.
                    kv("kind", jstr(&c.kind)),
                    kv("created_at", jstr(&web::fmt_iso(c.created_at))),
                ])
            })
            .collect();
        let status = match pr.status.as_str() {
            "merged" => "merged",
            "closed" => "closed",
            _ => "opened",
        };
        pull_rows.push(obj(vec![
            kv("number", pr.number.to_string()),
            kv("source_branch", jstr(&pr.source_branch)),
            kv("target_branch", jstr(&pr.target_branch)),
            kv("title", jstr(&pr.title)),
            kv("body", jstr(&pr.body)),
            kv("status", jstr(status)),
            kv("author", book.reference(pr.author_id)),
            kv(
                "merged_by",
                match pr.merged_by {
                    Some(m) => book.reference(m),
                    None => "null".to_string(),
                },
            ),
            kv(
                "merged_at",
                match pr.merged_at {
                    Some(ts) => jstr(&web::fmt_iso(ts)),
                    None => "null".to_string(),
                },
            ),
            kv("merge_method", jopt_str(&pr.merge_method)),
            kv("created_at", jstr(&web::fmt_iso(pr.created_at))),
            kv("updated_at", jstr(&web::fmt_iso(pr.updated_at))),
            kv("comments", arr(comment_json)),
        ]));
    }

    // ---- knowledge base ---------------------------------------------------
    let has_kb = !kb_categories.is_empty() || !kb_articles.is_empty();
    let mut kb_json: Option<String> = None;
    let mut n_kb_versions = 0usize;
    if has_kb {
        let category_json = kb_categories
            .iter()
            .map(|c| {
                obj(vec![
                    kv("id", c.id.to_string()),
                    kv("parent_id", jopt_i64(&c.parent_id)),
                    kv("title", jstr(&c.name)),
                    kv("description", jstr(&c.description)),
                    kv("created_at", jstr(&web::fmt_iso(c.created_at))),
                ])
            })
            .collect::<Vec<_>>();
        let mut article_rows: Vec<String> = Vec::new();
        for article in &kb_articles {
            book.add(&conn, article.author_id);
            let mut versions = db::list_kb_article_versions(&conn, article.id)
                .map_err(|e| e.to_string())?;
            versions.sort_by_key(|v| v.version);
            for v in &versions {
                book.add(&conn, v.author_id);
            }
            n_kb_versions += versions.len();
            let version_json = versions
                .iter()
                .map(|v| {
                    obj(vec![
                        kv("version", v.version.to_string()),
                        // `content`, not `summary`: the importer
                        // concatenates summary + content when both
                        // exist, so content alone round-trips the
                        // stored body byte for byte.
                        kv("content", jstr(&v.body)),
                        kv("author", book.reference(v.author_id)),
                        kv("comment", jstr(&v.comment)),
                        kv("created_at", jstr(&web::fmt_iso(v.created_at))),
                    ])
                })
                .collect();
            article_rows.push(obj(vec![
                kv("id", article.id.to_string()),
                kv("title", jstr(&article.title)),
                kv("category_id", jopt_i64(&article.category_id)),
                kv("author", book.reference(article.author_id)),
                kv("created_at", jstr(&web::fmt_iso(article.created_at))),
                kv("updated_at", jstr(&web::fmt_iso(article.updated_at))),
                kv("versions", arr(version_json)),
            ]));
        }
        kb_json = Some(obj(vec![
            kv("categories", arr(category_json)),
            kv("articles", arr(article_rows)),
        ]));
    }

    // ---- project.json / members.json / mapping.json -----------------------
    let project_json = {
        let mut pairs = vec![
            kv("key", jstr(&project.key)),
            kv("name", jstr(&project.name)),
            kv("description", jstr(&project.description)),
            kv("owner", book.reference(project.owner_id)),
            kv("created_at", jstr(&web::fmt_iso(project_created))),
        ];
        if let Some(repo) = &first_repo {
            pairs.push(kv(
                "repo",
                obj(vec![
                    kv("name", jstr(&repo.name)),
                    kv("mirror", jstr(&format!("repos/{}.git", repo.name))),
                ]),
            ));
        }
        obj(pairs)
    };
    let members_json = arr(members
        .iter()
        .map(|(uid, _, _, role)| {
            obj(vec![kv("user", book.reference(*uid)), kv("role", jstr(role))])
        })
        .collect());
    let identity_map = |names: &[String]| -> String {
        let mut pairs: Vec<(String, String)> =
            names.iter().map(|n| (n.clone(), jstr(n))).collect();
        pairs.sort();
        pairs.dedup();
        obj(pairs
            .into_iter()
            .map(|(k, v)| kv(&k, v))
            .collect())
    };
    let mapping_json = obj(vec![
        kv(
            "trackers",
            identity_map(&trackers.iter().map(|t| t.name.clone()).collect::<Vec<_>>()),
        ),
        kv(
            "statuses",
            identity_map(&statuses.iter().map(|s| s.name.clone()).collect::<Vec<_>>()),
        ),
        kv(
            "roles",
            obj(vec![
                kv("admin", jstr("admin")),
                kv("developer", jstr("developer")),
                kv("viewer", jstr("viewer")),
            ]),
        ),
        kv("activities", identity_map(&activities)),
        kv(
            "priorities",
            obj(vec![
                kv("低", "1".to_string()),
                kv("中", "2".to_string()),
                kv("高", "3".to_string()),
                kv("緊急", "4".to_string()),
            ]),
        ),
    ]);
    let manifest_json = obj(vec![
        kv("format", "1".to_string()),
        kv("source", jstr("okuninushi")),
        kv("projects", arr(vec![jstr(&project.key)])),
    ]);

    // ---- refuse to overwrite an existing export ---------------------------
    let project_dir = out_dir.join("projects").join(&key);
    if project_dir.exists() {
        return Err(format!(
            "export for project '{key}' already exists at {}; \
             refusing to overwrite (choose a different --out directory)",
            project_dir.display()
        ));
    }
    for repo in &repos {
        let dst = out_dir.join("repos").join(format!("{}.git", repo.name));
        if dst.exists() {
            return Err(format!(
                "repository mirror already exists at {}; \
                 refusing to overwrite (choose a different --out directory)",
                dst.display()
            ));
        }
    }

    // ---- mirror the repositories ------------------------------------------
    // The on-disk sources are bare repositories at
    // <data dir>/repos/<disk_path>; `git clone --mirror` copies every
    // ref, exactly the shape the importer copies into the target.
    let mut mirrored: Vec<String> = Vec::new();
    for repo in &repos {
        let src = config.data_dir.join("repos").join(&repo.disk_path);
        if !src.is_dir() {
            return Err(format!(
                "repository '{}' not found on disk at {}",
                repo.name,
                src.display()
            ));
        }
        let dst = out_dir.join("repos").join(format!("{}.git", repo.name));
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let output = Command::new("git")
            .arg("clone")
            .arg("--mirror")
            .arg(&src)
            .arg(&dst)
            .output()
            .map_err(|e| format!("run git clone --mirror: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "git clone --mirror of repository '{}' failed: {}",
                repo.name,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        mirrored.push(repo.name.clone());
    }

    // ---- write the JSON files ----------------------------------------------
    write_file(&out_dir.join("manifest.json"), &(manifest_json + "\n"))?;
    write_file(&out_dir.join("users.json"), &(book.users_json() + "\n"))?;
    write_file(&out_dir.join("mapping.json"), &(mapping_json + "\n"))?;
    write_file(&project_dir.join("project.json"), &(project_json + "\n"))?;
    write_file(&project_dir.join("members.json"), &(members_json + "\n"))?;
    write_file(&project_dir.join("issues.json"), &(arr(issue_rows) + "\n"))?;
    write_file(&project_dir.join("wiki.json"), &(arr(wiki_rows) + "\n"))?;
    write_file(&project_dir.join("pulls.json"), &(arr(pull_rows) + "\n"))?;
    if let Some(kb) = &kb_json {
        write_file(&project_dir.join("kb.json"), &(kb.clone() + "\n"))?;
    }

    // ---- report --------------------------------------------------------------
    println!("okuninushi: exported project '{key}' to {}", out_dir.display());
    println!("  repositories mirrored: {} ({})", mirrored.len(), mirrored.join(", "));
    println!("  users: {}", book.users.len());
    println!("  members: {}", members.len());
    println!("  issues: {} (journals: {}, time entries: {})", issues.len(), n_journals, n_time_entries);
    println!("  wiki pages: {}", wiki_pages.len());
    println!(
        "  pull requests: {} (repository '{}')",
        sorted_pulls.len(),
        first_repo.as_ref().map(|r| r.name.as_str()).unwrap_or("-")
    );
    if has_kb {
        println!(
            "  knowledge base: {} categories, {} articles ({} versions)",
            kb_categories.len(),
            kb_articles.len(),
            n_kb_versions
        );
    }
    println!("取り込み時は --mapping mapping.json を付けてください（ロールやトラッカー名をそのまま引き継ぐため）:");
    println!("  mikazuchi-import {} <data-dir> --mapping {}", out_dir.display(), out_dir.join("mapping.json").display());
    println!("含まれない物（自動では取り込まれません）:");
    if repos.len() > 1 {
        println!("  - 2つ目以降のリポジトリはミラーはありますが、取り込みで自動登録されるのは最初の1つ（{}）だけです", first_repo.as_ref().map(|r| r.name.as_str()).unwrap_or(""));
        println!("  - 最初のリポジトリ以外のプルリクエスト");
    }
    println!("  - チケットとコミットのリンク（Refs #n 等の紐付け）");
    println!("  - PR の行コメントのアンカー（対象ファイル・行）");
    println!("  - CI パイプラインと CI 変数");
    println!("  - Webhook の設定");
    println!("  - プロジェクト設定（AI 許可トグル、カンバン WIP 上限、PR テンプレート等）");
    Ok(())
}
