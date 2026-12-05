//! Integration checks for mikazuchi-import: build a fixture migration
//! export (Redmine-flavoured, incl. a real git mirror, kb.json and
//! work_time.json), import it into an empty data directory, and verify
//! the resulting Omoikane contents, the report file, conflict handling
//! and the server-lock refusal.

use std::fs;
use std::path::Path;
use std::process::Command;

use omoikane::{Db, Row, Value};

fn check(name: &str, ok: bool, detail: &str, results: &mut Vec<bool>) {
    println!("[{}] {}{}", if ok { "PASS" } else { "FAIL" }, name, if ok || detail.is_empty() { String::new() } else { format!(" -- {detail}") });
    results.push(ok);
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
}

fn col_idx(table: &str, name: &str) -> usize {
    let cols: &[&str] = match table {
        "users" => &["login", "display_name", "password_hash", "is_admin", "is_ai", "created_at", "locale"],
        "projects" => &["key", "name", "description", "owner_id", "created_at", "wip_limit", "ai_merge_allowed", "ai_direct_push_allowed"],
        "project_members" => &["project_id", "user_id", "role"],
        "repositories" => &["project_id", "name", "disk_path", "default_branch", "created_at"],
        "issues" => &["project_id", "number", "tracker_id", "status_id", "subject", "description", "author_id", "assignee_id", "priority", "start_date", "due_date", "estimated_hours", "done_ratio", "parent_issue_id", "created_at", "updated_at"],
        "journals" => &["issue_id", "user_id", "comment", "details", "created_at"],
        "time_entries" => &["issue_id", "user_id", "spent_on", "hours", "activity", "comment", "created_at"],
        "wiki_pages" => &["project_id", "title", "parent_id", "current_version", "created_by", "created_at", "updated_at"],
        "wiki_versions" => &["page_id", "version", "body", "author_id", "comment", "created_at"],
        "pull_requests" => &["repository_id", "number", "source_branch", "target_branch", "title", "body", "status", "author_id", "merged_by", "merged_at", "merge_method", "created_at", "updated_at"],
        "pr_comments" => &["pr_id", "user_id", "path", "line", "kind", "body", "created_at"],
        "trackers" => &["name", "position"],
        "issue_statuses" => &["name", "is_closed", "position"],
        "kb_categories" => &["project_id", "name", "description", "parent_id", "position", "created_by", "created_at", "updated_at"],
        "kb_articles" => &["project_id", "category_id", "title", "current_version", "author_id", "created_at", "updated_at"],
        "kb_article_versions" => &["article_id", "version", "body", "author_id", "comment", "created_at"],
        "search_docs" => &["kind", "title", "body", "ref_id", "project_id"],
        "holidays" => &["date", "name", "source", "created_at", "updated_at"],
        "daily_memos" => &["user_id", "date", "memo", "created_at", "updated_at"],
        "schema_meta" => &["name", "applied_at"],
        _ => panic!("unknown table {table}"),
    };
    cols.iter().position(|c| *c == name).unwrap()
}

fn text(row: &Row, table: &str, name: &str) -> String {
    match &row.values[col_idx(table, name)] {
        Value::Text(s) => s.clone(),
        Value::Int(i) => i.to_string(),
        _ => String::new(),
    }
}

fn int(row: &Row, table: &str, name: &str) -> Option<i64> {
    match &row.values[col_idx(table, name)] {
        Value::Int(i) => Some(*i),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

fn float(row: &Row, table: &str, name: &str) -> Option<f64> {
    match &row.values[col_idx(table, name)] {
        Value::Float(f) => Some(*f),
        Value::Int(i) => Some(*i as f64),
        _ => None,
    }
}

fn is_null(row: &Row, table: &str, name: &str) -> bool {
    matches!(row.values[col_idx(table, name)], Value::Null)
}

fn build_export(root: &Path) {
    let export = root.join("export");
    write(&export.join("manifest.json"), r#"{"format": 1, "source": "redmine", "source_url": "https://redmine.example.com", "projects": ["demo"]}"#);
    write(&export.join("users.json"), r#"[
      {"id": 3, "login": "carol", "name": "Carol C", "email": "carol@example.com"},
      {"id": 4, "login": "dave", "name": "Dave D", "email": "dave@example.com"}
    ]"#);
    let p = export.join("projects/demo");
    write(&p.join("project.json"), r#"{
      "key": "demo", "name": "Demo", "description": "Demo project",
      "owner": {"id": 3, "login": "carol", "name": "Carol C"},
      "created_at": "2024-01-05T08:00:00Z",
      "repo": {"name": "demo", "mirror": "repos/demo.git"}
    }"#);
    write(&p.join("members.json"), r#"[
      {"user": {"id": 3, "login": "carol", "name": "Carol C"}, "role": "Manager"},
      {"user": {"id": 4, "login": "dave", "name": "Dave D"}, "role": "Developer"}
    ]"#);
    write(&p.join("issues.json"), r#"[
      {
        "number": 11, "subject": "Installer crashes", "description": "Crash on start.",
        "tracker": "Bug", "status": {"name": "In Progress", "closed": false},
        "priority": "High", "labels": [],
        "author": {"id": 3, "login": "carol", "name": "Carol C"},
        "assignee": {"id": 4, "login": "dave", "name": "Dave D"},
        "parent_number": null, "start_date": "2024-02-01", "due_date": "2024-02-10",
        "estimated_hours": 4.5, "done_ratio": 30,
        "created_at": "2024-02-01T09:00:00Z", "updated_at": "2024-02-03T09:00:00Z",
        "journals": [
          {"kind": "comment", "user": {"id": 4, "login": "dave", "name": "Dave D"}, "comment": "Looking into it.", "details": "", "created_at": "2024-02-01T10:00:00Z"},
          {"kind": "detail", "user": {"id": 3, "login": "carol", "name": "Carol C"}, "comment": null, "details": "status_id: 1 -> 2", "created_at": "2024-02-01T11:00:00Z"}
        ],
        "time_entries": [
          {"user": {"id": 4, "login": "dave", "name": "Dave D"}, "spent_on": "2024-02-01", "hours": 2.5, "activity": "Development", "comment": "Initial investigation", "created_at": "2024-02-01T18:00:00Z"}
        ]
      },
      {
        "number": 12, "subject": "Sub task", "description": "",
        "tracker": "Task", "status": {"name": "New", "closed": false},
        "priority": "Normal", "labels": [],
        "author": {"id": 4, "login": "dave", "name": "Dave D"},
        "assignee": null, "parent_number": 11, "start_date": null, "due_date": null,
        "estimated_hours": null, "done_ratio": 0,
        "created_at": "2024-02-02T09:00:00Z", "updated_at": "2024-02-02T09:00:00Z",
        "journals": [], "time_entries": []
      }
    ]"#);
    write(&p.join("wiki.json"), r#"[
      {"title": "Guide", "parent_title": null, "versions": [
        {"version": 1, "body": "First draft of the guide.", "author": {"id": 3, "login": "carol", "name": "Carol C"}, "comment": "", "created_at": "2024-02-01T09:00:00Z"},
        {"version": 2, "body": "Second version of the guide.", "author": {"id": 3, "login": "carol", "name": "Carol C"}, "comment": "Expanded", "created_at": "2024-02-05T09:00:00Z"}
      ]},
      {"title": "GuideChild", "parent_title": "Guide", "versions": [
        {"version": 1, "body": "Child page body.", "author": {"id": 4, "login": "dave", "name": "Dave D"}, "comment": "", "created_at": "2024-02-06T09:00:00Z"}
      ]}
    ]"#);
    write(&p.join("pulls.json"), r#"[
      {"number": 5, "source_branch": "fix-login", "target_branch": "main", "title": "Fix login",
       "body": "Fixes it.", "status": "merged",
       "author": {"id": 4, "login": "dave", "name": "Dave D"},
       "merged_by": {"id": 3, "login": "carol", "name": "Carol C"},
       "merged_at": "2024-02-03T12:00:00Z", "merge_method": "merge",
       "created_at": "2024-02-02T10:00:00Z", "updated_at": "2024-02-03T12:00:00Z",
       "comments": [{"user": {"id": 3, "login": "carol", "name": "Carol C"}, "body": "Looks good.", "kind": "comment", "created_at": "2024-02-03T11:00:00Z"}]},
      {"number": 6, "source_branch": "missing-branch", "target_branch": "main", "title": "Ghost",
       "body": "", "status": "opened",
       "author": {"id": 4, "login": "dave", "name": "Dave D"},
       "merged_by": null, "merged_at": null, "merge_method": null,
       "created_at": "2024-02-04T10:00:00Z", "updated_at": "2024-02-04T10:00:00Z",
       "comments": []},
      {"number": 7, "source_branch": "merged-gone", "target_branch": "main", "title": "Merged then branch deleted",
       "body": "Was merged; the source branch was deleted afterwards.", "status": "merged",
       "author": {"id": 4, "login": "dave", "name": "Dave D"},
       "merged_by": {"id": 3, "login": "carol", "name": "Carol C"},
       "merged_at": "2024-02-05T12:00:00Z", "merge_method": "merge",
       "created_at": "2024-02-04T09:00:00Z", "updated_at": "2024-02-05T12:00:00Z",
       "comments": [{"user": {"id": 3, "login": "carol", "name": "Carol C"}, "body": "Merging.", "kind": "comment", "created_at": "2024-02-05T11:00:00Z"}]}
    ]"#);
    write(&p.join("kb.json"), r#"{
      "categories": [
        {"id": 1, "title": "Guides", "description": "How-to articles", "parent_id": null, "project_id": 5, "lft": 1, "rgt": 4, "created_at": "2024-01-01T09:00:00Z", "updated_at": "2024-01-01T09:00:00Z"},
        {"id": 2, "title": "Install", "description": null, "parent_id": 1, "project_id": 5, "lft": 2, "rgt": 3, "created_at": "2024-01-02T09:00:00Z", "updated_at": "2024-01-02T09:00:00Z"}
      ],
      "articles": [
        {"id": 10, "title": "How to install", "summary": "s", "content": "body", "category_id": 2, "project_id": 5, "author": {"id": 3, "login": "carol", "name": "Carol C"}, "updater": null, "version": 2, "version_comment": "", "tags": ["guide"], "created_at": "2024-03-01T09:00:00Z", "updated_at": "2024-03-05T09:00:00Z", "versions": [
          {"version": 1, "title": "How to install", "summary": "s", "content": "old body", "author": {"id": 3, "login": "carol", "name": "Carol C"}, "updater": {"id": 3, "login": "carol", "name": "Carol C"}, "comment": "", "created_at": "2024-03-01T09:00:00Z", "updated_at": "2024-03-01T09:00:00Z"},
          {"version": 2, "title": "How to install", "summary": "s", "content": "body", "author": {"id": 3, "login": "carol", "name": "Carol C"}, "updater": {"id": 4, "login": "dave", "name": "Dave D"}, "comment": "Second version", "created_at": "2024-03-05T09:00:00Z", "updated_at": "2024-03-05T09:00:00Z"}
        ]},
        {"id": 11, "title": "Second", "summary": null, "content": "body2", "category_id": 1, "project_id": 5, "author": {"id": 4, "login": "dave", "name": "Dave D"}, "updater": null, "version": 1, "version_comment": "", "tags": [], "created_at": "2024-03-02T09:00:00Z", "updated_at": "2024-03-02T09:00:00Z", "versions": []}
      ]
    }"#);
    write(&export.join("work_time.json"), r#"{"tables": {"wt_ticket_relays": [{"id": 1, "issue_id": 11, "relay_issue_id": 12, "dsp_pos": 1}], "wt_daily_memos": [{"id": 1, "user_id": 4, "day": "2024-02-01", "memo": "Worked on the installer"}, {"id": 2, "user_id": 99, "day": "2024-02-02", "memo": "Ghost user memo"}, {"id": 3, "user_id": 4, "day": "2024-02-05", "memo": ""}], "wt_holidays": [{"id": 1, "user_id": 4, "day": "2024-02-03", "deleted_on": null, "deleted_by": null}, {"id": 2, "holiday": "2024-02-11", "created_on": "2024-01-01 09:00:00", "created_by": 4, "deleted_on": null, "deleted_by": null}, {"id": 3, "user_id": 4, "day": "2024-02-14", "deleted_on": "2024-02-10 00:00:00", "deleted_by": 4}], "wt_member_orders": [], "wt_project_orders": [], "user_issue_months": []}}"#);

    // A real git repository, mirrored into the export.
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-b", "main"]);
    write(&work.join("README.md"), "# demo\n");
    git(&work, &["add", "."]);
    git(&work, &["-c", "user.email=t@example.com", "-c", "user.name=T", "commit", "-m", "initial"]);
    git(&work, &["branch", "fix-login"]);
    let mirror = export.join("repos/demo.git");
    fs::create_dir_all(mirror.parent().unwrap()).unwrap();
    let out = Command::new("git")
        .args(["clone", "--mirror"])
        .arg(&work)
        .arg(&mirror)
        .output()
        .unwrap();
    assert!(out.status.success(), "mirror clone failed: {}", String::from_utf8_lossy(&out.stderr));
}

fn run_import(export: &Path, data: &Path, extra: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mikazuchi-import"));
    cmd.arg(export).arg(data).args(extra);
    cmd.output().unwrap()
}

#[test]
fn migration_import_end_to_end() {
    let mut results: Vec<bool> = Vec::new();
    let root = std::env::temp_dir().join(format!("okuninushi-migration-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    build_export(&root);
    let export = root.join("export");
    let data = root.join("data");

    // ---- first import ------------------------------------------------
    let out = run_import(&export, &data, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    check("import exits 0", out.status.success(), &format!("{stdout} {stderr}"), &mut results);

    let report_path = export.join("import-report.json");
    let report = fs::read_to_string(&report_path).unwrap_or_default();
    check("report written", !report.is_empty(), "", &mut results);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&report_path).unwrap().permissions().mode() & 0o777;
        check("report permissions 0600", mode == 0o600, &format!("mode {mode:o}"), &mut results);
    }
    check("report lists created users", report.contains("\"login\":\"carol\"") && report.contains("\"login\":\"dave\""), "", &mut results);
    check("report marks kb imported", report.contains("\"kb\":{\"status\":\"imported\"") && report.contains("\"categories\":2") && report.contains("\"articles\":2"), "", &mut results);
    check("report marks work_time preserved", report.contains("preserved_only"), "", &mut results);
    check("report marks wt_holidays imported", report.contains("\"holidays\":{\"status\":\"imported\",\"imported\":2,\"skipped\":1}"), &report, &mut results);
    check("report marks wt_daily_memos imported", report.contains("\"daily_memos\":{\"status\":\"imported\",\"imported\":1,\"skipped\":2}"), &report, &mut results);
    // Extract carol's password from the report and prove it never leaked to stdout.
    let password = report
        .split("\"login\":\"carol\"")
        .nth(1)
        .and_then(|tail| tail.split("\"password\":\"").nth(1))
        .and_then(|tail| tail.split('"').next())
        .unwrap_or("")
        .to_string();
    check("report contains a real password", password.len() >= 16, "", &mut results);
    check("password not printed to stdout", !password.is_empty() && !stdout.contains(&password), "", &mut results);

    // ---- database contents --------------------------------------------
    let db = Db::open(data.join("okuninushi.db")).unwrap();
    let users = db.scan("users").unwrap();
    check("users imported", users.len() == 2, &format!("{} users", users.len()), &mut results);
    let carol = users.iter().find(|r| text(r, "users", "login") == "carol").unwrap();
    let carol_id = carol.rowid as i64;
    let hash = text(carol, "users", "password_hash");
    check("password stored as argon2 PHC", hash.starts_with("$argon2id$"), &hash, &mut results);

    let projects = db.scan("projects").unwrap();
    check("project imported", projects.len() == 1 && text(&projects[0], "projects", "key") == "demo", "", &mut results);
    let project_id = projects[0].rowid as i64;
    check("project owner is carol", int(&projects[0], "projects", "owner_id") == Some(carol_id), "", &mut results);
    check("project created_at preserved", int(&projects[0], "projects", "created_at") == Some(1704441600), "", &mut results);

    let members = db.scan("project_members").unwrap();
    let roles: Vec<(i64, String)> = members.iter().map(|r| (int(r, "project_members", "user_id").unwrap(), text(r, "project_members", "role"))).collect();
    check("members with mapped roles", roles.len() == 2 && roles.iter().any(|(u, r)| *u == carol_id && r == "admin") && roles.iter().any(|(_, r)| r == "developer"), &format!("{roles:?}"), &mut results);

    let repos = db.scan("repositories").unwrap();
    check("repository registered", repos.len() == 1 && text(&repos[0], "repositories", "disk_path") == "demo/demo.git" && text(&repos[0], "repositories", "default_branch") == "main", "", &mut results);
    check("repository placed on disk", data.join("repos/demo/demo.git/HEAD").exists(), "", &mut results);

    let trackers = db.scan("trackers").unwrap();
    let tracker_name = |id: i64| trackers.iter().find(|r| r.rowid as i64 == id).map(|r| text(r, "trackers", "name")).unwrap_or_default();
    let statuses = db.scan("issue_statuses").unwrap();
    let status_name = |id: i64| statuses.iter().find(|r| r.rowid as i64 == id).map(|r| text(r, "issue_statuses", "name")).unwrap_or_default();

    let issues = db.scan("issues").unwrap();
    check("issues imported", issues.len() == 2, "", &mut results);
    let i11 = issues.iter().find(|r| int(r, "issues", "number") == Some(11)).unwrap();
    let i12 = issues.iter().find(|r| int(r, "issues", "number") == Some(12)).unwrap();
    check("issue tracker mapped (Bug->バグ)", tracker_name(int(i11, "issues", "tracker_id").unwrap()) == "バグ", "", &mut results);
    check("issue status mapped (In Progress->進行中)", status_name(int(i11, "issues", "status_id").unwrap()) == "進行中", "", &mut results);
    check("issue priority mapped (High->3)", int(i11, "issues", "priority") == Some(3), "", &mut results);
    check("issue estimate preserved", float(i11, "issues", "estimated_hours") == Some(4.5), "", &mut results);
    check("parent link resolved", int(i12, "issues", "parent_issue_id") == Some(i11.rowid as i64), "", &mut results);
    check("issue created_at preserved", int(i11, "issues", "created_at") == Some(1706778000), "", &mut results);

    let journals = db.scan("journals").unwrap();
    check("journals imported", journals.len() == 2, "", &mut results);
    let comment_j = journals.iter().find(|r| !is_null(r, "journals", "comment"));
    let detail_j = journals.iter().find(|r| is_null(r, "journals", "comment"));
    check("comment journal", comment_j.map(|r| text(r, "journals", "comment")) == Some("Looking into it.".to_string()), "", &mut results);
    check("detail journal", detail_j.map(|r| text(r, "journals", "details")) == Some("status_id: 1 -> 2".to_string()), "", &mut results);

    let entries = db.scan("time_entries").unwrap();
    check("time entry imported", entries.len() == 1 && float(&entries[0], "time_entries", "hours") == Some(2.5), "", &mut results);
    check("activity mapped (Development->開発)", entries.len() == 1 && text(&entries[0], "time_entries", "activity") == "開発", "", &mut results);

    let pages = db.scan("wiki_pages").unwrap();
    check("wiki pages imported", pages.len() == 2, "", &mut results);
    let guide = pages.iter().find(|r| text(r, "wiki_pages", "title") == "Guide").unwrap();
    let child = pages.iter().find(|r| text(r, "wiki_pages", "title") == "GuideChild").unwrap();
    check("wiki current_version", int(guide, "wiki_pages", "current_version") == Some(2), "", &mut results);
    check("wiki parent resolved", int(child, "wiki_pages", "parent_id") == Some(guide.rowid as i64), "", &mut results);
    let versions = db.scan("wiki_versions").unwrap();
    check("wiki versions imported", versions.len() == 3, &format!("{} versions", versions.len()), &mut results);

    let pulls = db.scan("pull_requests").unwrap();
    let pull_numbers: Vec<i64> = pulls.iter().filter_map(|r| int(r, "pull_requests", "number")).collect();
    check("PRs imported incl. merged-without-branch, ghost PR skipped", pulls.len() == 2 && pull_numbers.contains(&5) && pull_numbers.contains(&7), &format!("{} pulls: {pull_numbers:?}", pulls.len()), &mut results);
    let pr5 = pulls.iter().find(|r| int(r, "pull_requests", "number") == Some(5)).unwrap();
    check("PR status merged", text(pr5, "pull_requests", "status") == "merged", "", &mut results);
    // A merged PR whose source branch was deleted after
    // the merge is kept as a record (branch names as plain text), and
    // the report lists both it and the skipped open PR with a reason.
    let pr7 = pulls.iter().find(|r| int(r, "pull_requests", "number") == Some(7)).unwrap();
    check("merged PR without branch kept as record", text(pr7, "pull_requests", "status") == "merged" && text(pr7, "pull_requests", "source_branch") == "merged-gone" && text(pr7, "pull_requests", "target_branch") == "main", "", &mut results);
    check("report counts PR skips", report.contains("\"pull_requests_skipped\":1"), &report, &mut results);
    check("report lists skipped PR with reason", report.contains("\"pull_requests_skipped_detail\"") && report.contains("\"number\":6") && report.contains("source branch is not in the mirror"), &report, &mut results);
    check("report lists merged-without-branch PR", report.contains("\"pull_requests_merged_without_branch\"") && report.contains("\"number\":7") && report.contains("\"missing\":\"source branch\""), &report, &mut results);
    check("report warns about merged PR without branch", report.contains("merged PR #7 imported as a record"), &report, &mut results);
    let pr_comments = db.scan("pr_comments").unwrap();
    check("PR comments imported", pr_comments.len() == 2, &format!("{} comments", pr_comments.len()), &mut results);

    let kb_cats = db.scan("kb_categories").unwrap();
    check("KB categories imported", kb_cats.len() == 2, &format!("{} categories", kb_cats.len()), &mut results);
    let guides = kb_cats.iter().find(|r| text(r, "kb_categories", "name") == "Guides").unwrap();
    let install = kb_cats.iter().find(|r| text(r, "kb_categories", "name") == "Install").unwrap();
    check("KB category hierarchy + position", is_null(guides, "kb_categories", "parent_id") && int(install, "kb_categories", "parent_id") == Some(guides.rowid as i64) && int(guides, "kb_categories", "position") == Some(1) && int(install, "kb_categories", "position") == Some(1), "", &mut results);
    check("KB category created_by is owner", int(guides, "kb_categories", "created_by") == Some(carol_id), "", &mut results);
    let kb_articles = db.scan("kb_articles").unwrap();
    check("KB articles imported", kb_articles.len() == 2, "", &mut results);
    let howto = kb_articles.iter().find(|r| text(r, "kb_articles", "title") == "How to install").unwrap();
    check("KB article category + current_version", int(howto, "kb_articles", "category_id") == Some(install.rowid as i64) && int(howto, "kb_articles", "current_version") == Some(2), "", &mut results);
    let kb_versions = db.scan("kb_article_versions").unwrap();
    check("KB versions imported (2 + 1 fallback)", kb_versions.len() == 3, &format!("{} versions", kb_versions.len()), &mut results);
    let v2 = kb_versions.iter().find(|r| int(r, "kb_article_versions", "article_id") == Some(howto.rowid as i64) && int(r, "kb_article_versions", "version") == Some(2)).unwrap();
    check("KB current body = summary + content", text(v2, "kb_article_versions", "body") == "s\n\nbody", "", &mut results);
    check("KB version editor is updater", text(v2, "kb_article_versions", "comment") == "Second version", "", &mut results);

    let docs = db.scan("search_docs").unwrap();
    check("search docs written", docs.len() == 6, &format!("{} docs", docs.len()), &mut results);
    check("KB search doc present", docs.iter().any(|r| text(r, "search_docs", "kind") == "kb" && text(r, "search_docs", "title") == "How to install"), "", &mut results);
    let meta = db.scan("schema_meta").unwrap();
    check("schema steps recorded", meta.iter().any(|r| text(r, "schema_meta", "name") == "0011_knowledge_base"), "", &mut results);
    check("schema step 0012_holidays recorded", meta.iter().any(|r| text(r, "schema_meta", "name") == "0012_holidays"), "", &mut results);

    // wt_holidays: the two active rows (one keyed "day", one keyed
    // "holiday") land in the calendar with source "import"; the
    // soft-deleted row does not.
    let hols = db.scan("holidays").unwrap();
    let mut hol_dates: Vec<String> = hols.iter().map(|r| text(r, "holidays", "date")).collect();
    hol_dates.sort();
    check("wt_holidays imported into the calendar", hols.len() == 2 && hol_dates == vec!["2024-02-03".to_string(), "2024-02-11".to_string()], &format!("{hol_dates:?}"), &mut results);
    check("imported holidays carry source=import", hols.iter().all(|r| text(r, "holidays", "source") == "import"), "", &mut results);
    check("schema step 0013_daily_memos recorded", meta.iter().any(|r| text(r, "schema_meta", "name") == "0013_daily_memos"), "", &mut results);

    // wt_daily_memos: dave's memo lands under his imported user id;
    // the ghost user's row and the empty memo do not.
    let dave_id = users.iter().find(|r| text(r, "users", "login") == "dave").unwrap().rowid as i64;
    let memos = db.scan("daily_memos").unwrap();
    check("wt_daily_memos imported for known users only", memos.len() == 1
        && int(&memos[0], "daily_memos", "user_id") == Some(dave_id)
        && text(&memos[0], "daily_memos", "date") == "2024-02-01"
        && text(&memos[0], "daily_memos", "memo") == "Worked on the installer",
        &format!("{} memos", memos.len()), &mut results);
    drop(db);

    // ---- conflict handling ---------------------------------------------
    let out2 = run_import(&export, &data, &[]);
    check("re-import without --force refused (exit 1)", out2.status.code() == Some(1), &format!("{:?}", out2.status.code()), &mut results);
    let out3 = run_import(&export, &data, &["--force"]);
    check("re-import with --force exits 0", out3.status.success(), "", &mut results);
    let report3 = fs::read_to_string(&report_path).unwrap_or_default();
    check("--force run skips conflicting project", report3.contains("skipped_conflict"), "", &mut results);
    let db = Db::open(data.join("okuninushi.db")).unwrap();
    check("no duplicate users after --force run", db.scan("users").unwrap().len() == 2, "", &mut results);
    check("no duplicate projects after --force run", db.scan("projects").unwrap().len() == 1, "", &mut results);
    check("no duplicate holidays after --force run", db.scan("holidays").unwrap().len() == 2, "", &mut results);
    check("no duplicate daily memos after --force run", db.scan("daily_memos").unwrap().len() == 1, "", &mut results);
    drop(db);

    // ---- server lock ------------------------------------------------------
    fs::write(data.join("okuninushi.lock"), format!("{}\n", std::process::id())).unwrap();
    let out4 = run_import(&export, &data, &["--force"]);
    check("live server lock refused (exit 1)", out4.status.code() == Some(1), &format!("{:?}", out4.status.code()), &mut results);
    fs::remove_file(data.join("okuninushi.lock")).unwrap();

    let failed = results.iter().filter(|r| !**r).count();
    println!("\n{}/{} checks passed", results.len() - failed, results.len());
    let _ = fs::remove_dir_all(&root);
    assert_eq!(failed, 0, "{failed} migration checks failed");
    let _ = project_id;
}
