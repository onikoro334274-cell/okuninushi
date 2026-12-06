//! Integration checks for `mikazuchi-import --project-map`: a
//! Redmine-flavoured export merged into a project that an earlier
//! import already created under a different key.  Verifies that
//! colliding issue numbers are renumbered (and reported), that
//! journals / time entries / wiki / KB land on the right rows, that
//! users are reused by login, and that re-running the same merge
//! adds nothing.

use std::fs;
use std::path::Path;
use std::process::Command;

use omoikane::{Db, Row, Value};

fn check(name: &str, ok: bool, detail: &str, results: &mut Vec<bool>) {
    println!(
        "[{}] {}{}",
        if ok { "PASS" } else { "FAIL" },
        name,
        if ok || detail.is_empty() {
            String::new()
        } else {
            format!(" -- {detail}")
        }
    );
    results.push(ok);
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn col_idx(table: &str, name: &str) -> usize {
    let cols: &[&str] = match table {
        "users" => &["login", "display_name", "password_hash", "is_admin", "is_ai", "created_at", "locale"],
        "projects" => &["key", "name", "description", "owner_id", "created_at", "wip_limit", "ai_merge_allowed", "ai_direct_push_allowed"],
        "project_members" => &["project_id", "user_id", "role"],
        "issues" => &["project_id", "number", "tracker_id", "status_id", "subject", "description", "author_id", "assignee_id", "priority", "start_date", "due_date", "estimated_hours", "done_ratio", "parent_issue_id", "created_at", "updated_at"],
        "journals" => &["issue_id", "user_id", "comment", "details", "created_at"],
        "time_entries" => &["issue_id", "user_id", "spent_on", "hours", "activity", "comment", "created_at"],
        "wiki_pages" => &["project_id", "title", "parent_id", "current_version", "created_by", "created_at", "updated_at"],
        "wiki_versions" => &["page_id", "version", "body", "author_id", "comment", "created_at"],
        "kb_categories" => &["project_id", "name", "description", "parent_id", "position", "created_by", "created_at", "updated_at"],
        "kb_articles" => &["project_id", "category_id", "title", "current_version", "author_id", "created_at", "updated_at"],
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

const ALICE: &str = r#"{"id": 1, "login": "alice", "name": "Alice A"}"#;
const BOB: &str = r#"{"id": 2, "login": "bob", "name": "Bob B"}"#;
// The same login as in the first export, under a different source id.
const ALICE_REDMINE: &str = r#"{"id": 9, "login": "alice", "name": "Alice A"}"#;
const CAROL: &str = r#"{"id": 10, "login": "carol", "name": "Carol C"}"#;

fn build_first_export(root: &Path) {
    let export = root.join("export1");
    write(
        &export.join("manifest.json"),
        r#"{"format": 1, "source": "gitlab", "projects": ["existing"]}"#,
    );
    write(
        &export.join("users.json"),
        &format!(r#"[{ALICE}, {BOB}]"#),
    );
    let p = export.join("projects/existing");
    write(
        &p.join("project.json"),
        &format!(
            r#"{{"key": "existing", "name": "Existing Project", "description": "first import",
                 "owner": {ALICE}, "created_at": "2024-01-05T08:00:00Z", "repo": null}}"#
        ),
    );
    write(
        &p.join("members.json"),
        &format!(
            r#"[{{"user": {ALICE}, "role": "Manager"}}, {{"user": {BOB}, "role": "Developer"}}]"#
        ),
    );
    write(
        &p.join("issues.json"),
        &format!(
            r#"[
              {{"number": 1, "subject": "Existing one", "description": "", "tracker": "Bug",
               "status": {{"name": "New", "closed": false}}, "priority": "Normal", "labels": [],
               "author": {ALICE}, "assignee": null, "parent_number": null,
               "start_date": null, "due_date": null, "estimated_hours": null, "done_ratio": 0,
               "created_at": "2024-02-01T09:00:00Z", "updated_at": "2024-02-01T09:00:00Z",
               "journals": [], "time_entries": []}},
              {{"number": 2, "subject": "Existing two", "description": "", "tracker": "Task",
               "status": {{"name": "New", "closed": false}}, "priority": "Normal", "labels": [],
               "author": {BOB}, "assignee": null, "parent_number": null,
               "start_date": null, "due_date": null, "estimated_hours": null, "done_ratio": 0,
               "created_at": "2024-02-02T09:00:00Z", "updated_at": "2024-02-02T09:00:00Z",
               "journals": [], "time_entries": []}}
            ]"#
        ),
    );
    write(
        &p.join("wiki.json"),
        &format!(
            r#"[{{"title": "Guide", "parent_title": null, "versions": [
                   {{"version": 1, "body": "Original guide.", "author": {ALICE},
                    "comment": "", "created_at": "2024-02-01T09:00:00Z"}}]}}]"#
        ),
    );
    write(&p.join("pulls.json"), "[]");
}

fn redmine_issues(extra_journal: bool, extra_issue: bool) -> String {
    let journal2 = if extra_journal {
        format!(
            r#", {{"kind": "comment", "user": {CAROL}, "comment": "Second note.",
                    "details": "", "created_at": "2024-03-02T10:00:00Z"}}"#
        )
    } else {
        String::new()
    };
    let issue6 = if extra_issue {
        format!(
            r#",
              {{"number": 6, "subject": "Redmine six", "description": "", "tracker": "Task",
               "status": {{"name": "New", "closed": false}}, "priority": "Normal", "labels": [],
               "author": {CAROL}, "assignee": null, "parent_number": null,
               "start_date": null, "due_date": null, "estimated_hours": null, "done_ratio": 0,
               "created_at": "2024-03-03T09:00:00Z", "updated_at": "2024-03-03T09:00:00Z",
               "journals": [], "time_entries": []}}"#
        )
    } else {
        String::new()
    };
    format!(
        r#"[
          {{"number": 1, "subject": "Redmine one", "description": "from redmine", "tracker": "Bug",
           "status": {{"name": "In Progress", "closed": false}}, "priority": "High", "labels": [],
           "author": {CAROL}, "assignee": {ALICE_REDMINE}, "parent_number": null,
           "start_date": null, "due_date": null, "estimated_hours": null, "done_ratio": 10,
           "created_at": "2024-03-01T09:00:00Z", "updated_at": "2024-03-01T09:00:00Z",
           "journals": [
             {{"kind": "comment", "user": {CAROL}, "comment": "Redmine note on one.",
              "details": "", "created_at": "2024-03-01T10:00:00Z"}}{journal2}
           ],
           "time_entries": [
             {{"user": {CAROL}, "spent_on": "2024-03-01", "hours": 1.5,
              "activity": "Development", "comment": "work", "created_at": "2024-03-01T18:00:00Z"}}
           ]}},
          {{"number": 5, "subject": "Redmine five", "description": "", "tracker": "Task",
           "status": {{"name": "New", "closed": false}}, "priority": "Normal", "labels": [],
           "author": {ALICE_REDMINE}, "assignee": null, "parent_number": 1,
           "start_date": null, "due_date": null, "estimated_hours": null, "done_ratio": 0,
           "created_at": "2024-03-02T09:00:00Z", "updated_at": "2024-03-02T09:00:00Z",
           "journals": [], "time_entries": []}}{issue6}
        ]"#
    )
}

fn build_redmine_export(root: &Path) {
    let export = root.join("export2");
    write(
        &export.join("manifest.json"),
        r#"{"format": 1, "source": "redmine", "projects": ["redmineproj"]}"#,
    );
    write(
        &export.join("users.json"),
        &format!(r#"[{ALICE_REDMINE}, {CAROL}]"#),
    );
    let p = export.join("projects/redmineproj");
    write(
        &p.join("project.json"),
        r#"{"key": "redmineproj", "name": "Redmine Project", "description": "second import",
            "owner": null, "created_at": "2024-01-20T08:00:00Z", "repo": null}"#,
    );
    write(
        &p.join("members.json"),
        &format!(
            r#"[{{"user": {ALICE_REDMINE}, "role": "Manager"}}, {{"user": {CAROL}, "role": "Developer"}}]"#
        ),
    );
    write(&p.join("issues.json"), &redmine_issues(false, false));
    write(
        &p.join("wiki.json"),
        &format!(
            r#"[
              {{"title": "Guide", "parent_title": null, "versions": [
                {{"version": 1, "body": "Redmine guide body.", "author": {CAROL},
                 "comment": "", "created_at": "2024-03-01T09:00:00Z"}}]}},
              {{"title": "RedmineGuide", "parent_title": null, "versions": [
                {{"version": 1, "body": "Redmine-only page.", "author": {CAROL},
                 "comment": "", "created_at": "2024-03-01T09:00:00Z"}}]}}
            ]"#
        ),
    );
    write(&p.join("pulls.json"), "[]");
    write(
        &p.join("kb.json"),
        &format!(
            r#"{{
              "categories": [
                {{"id": 1, "title": "Handbook", "description": "", "parent_id": null,
                 "project_id": 7, "lft": 1, "rgt": 2,
                 "created_at": "2024-03-01T09:00:00Z", "updated_at": "2024-03-01T09:00:00Z"}}
              ],
              "articles": [
                {{"id": 10, "title": "Redmine KB article", "summary": null, "content": "kb body",
                 "category_id": 1, "project_id": 7, "author": {CAROL}, "updater": null,
                 "version": 1, "version_comment": "", "tags": [],
                 "created_at": "2024-03-01T09:00:00Z", "updated_at": "2024-03-01T09:00:00Z",
                 "versions": []}}
              ]
            }}"#
        ),
    );
}

fn run_import(export: &Path, data: &Path, extra: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mikazuchi-import"));
    cmd.arg(export).arg(data).args(extra);
    cmd.output().unwrap()
}

fn counts(data: &Path) -> (usize, usize, usize, usize, usize, usize) {
    let db = Db::open(data.join("okuninushi.db")).unwrap();
    (
        db.scan("projects").unwrap().len(),
        db.scan("users").unwrap().len(),
        db.scan("issues").unwrap().len(),
        db.scan("journals").unwrap().len(),
        db.scan("time_entries").unwrap().len(),
        db.scan("wiki_pages").unwrap().len(),
    )
}

#[test]
fn project_map_merges_into_existing_project() {
    let mut results: Vec<bool> = Vec::new();
    let root = std::env::temp_dir().join(format!(
        "okuninushi-project-map-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    build_first_export(&root);
    build_redmine_export(&root);
    let export1 = root.join("export1");
    let export2 = root.join("export2");
    let data = root.join("data");

    // ---- first import: the pre-existing project -------------------
    let out = run_import(&export1, &data, &[]);
    check(
        "first import exits 0",
        out.status.success(),
        &String::from_utf8_lossy(&out.stderr),
        &mut results,
    );

    // ---- mapped import ---------------------------------------------
    let out = run_import(
        &export2,
        &data,
        &["--project-map", "redmineproj=existing"],
    );
    check(
        "mapped import exits 0",
        out.status.success(),
        &String::from_utf8_lossy(&out.stderr),
        &mut results,
    );
    let report = fs::read_to_string(export2.join("import-report.json")).unwrap_or_default();
    check(
        "report records the merge",
        report.contains("\"mode\":\"into_existing\"")
            && report.contains("\"source_key\":\"redmineproj\"")
            && report.contains("\"target_key\":\"existing\""),
        &report,
        &mut results,
    );
    check(
        "report lists the renumbering (source 1 -> assigned 3)",
        report.contains("\"issues_renumbered\":1")
            && report.contains("\"source_number\":1")
            && report.contains("\"assigned_number\":3"),
        &report,
        &mut results,
    );

    {
        let db = Db::open(data.join("okuninushi.db")).unwrap();
        let projects = db.scan("projects").unwrap();
        check(
            "still exactly one project, under the target key and name",
            projects.len() == 1
                && text(&projects[0], "projects", "key") == "existing"
                && text(&projects[0], "projects", "name") == "Existing Project",
            "",
            &mut results,
        );
        let project_id = projects[0].rowid as i64;
        let users = db.scan("users").unwrap();
        check(
            "users reused by login (alice not duplicated, carol added)",
            users.len() == 3
                && users.iter().filter(|r| text(r, "users", "login") == "alice").count() == 1,
            &format!("{} users", users.len()),
            &mut results,
        );
        let carol_id = users
            .iter()
            .find(|r| text(r, "users", "login") == "carol")
            .unwrap()
            .rowid as i64;
        let members = db.scan("project_members").unwrap();
        check(
            "new member joined the existing project",
            members.iter().any(|r| {
                int(r, "project_members", "project_id") == Some(project_id)
                    && int(r, "project_members", "user_id") == Some(carol_id)
            }),
            "",
            &mut results,
        );
        let issues = db.scan("issues").unwrap();
        let mut numbers: Vec<i64> = issues
            .iter()
            .filter_map(|r| int(r, "issues", "number"))
            .collect();
        numbers.sort();
        check(
            "issues merged: free number kept, collision renumbered",
            issues.len() == 4 && numbers == vec![1, 2, 3, 5],
            &format!("{numbers:?}"),
            &mut results,
        );
        let by_number = |n: i64| issues.iter().find(|r| int(r, "issues", "number") == Some(n)).unwrap();
        check(
            "pre-existing issue 1 untouched",
            text(by_number(1), "issues", "subject") == "Existing one",
            "",
            &mut results,
        );
        let renumbered = by_number(3);
        check(
            "renumbered issue carries the Redmine subject",
            text(renumbered, "issues", "subject") == "Redmine one",
            "",
            &mut results,
        );
        check(
            "kept-number issue is the Redmine one",
            text(by_number(5), "issues", "subject") == "Redmine five",
            "",
            &mut results,
        );
        check(
            "parent link resolves to the renumbered parent row",
            int(by_number(5), "issues", "parent_issue_id") == Some(renumbered.rowid as i64),
            "",
            &mut results,
        );
        let journals = db.scan("journals").unwrap();
        check(
            "journal attached to the renumbered issue, not to issue 1",
            journals.len() == 1
                && int(&journals[0], "journals", "issue_id") == Some(renumbered.rowid as i64)
                && text(&journals[0], "journals", "comment") == "Redmine note on one.",
            &format!("{} journals", journals.len()),
            &mut results,
        );
        let entries = db.scan("time_entries").unwrap();
        check(
            "time entry attached to the renumbered issue",
            entries.len() == 1
                && int(&entries[0], "time_entries", "issue_id") == Some(renumbered.rowid as i64)
                && float(&entries[0], "time_entries", "hours") == Some(1.5),
            "",
            &mut results,
        );
        let pages = db.scan("wiki_pages").unwrap();
        check(
            "wiki: new page added to the existing project",
            pages.len() == 2
                && pages.iter().any(|r| {
                    text(r, "wiki_pages", "title") == "RedmineGuide"
                        && int(r, "wiki_pages", "project_id") == Some(project_id)
                }),
            &format!("{} pages", pages.len()),
            &mut results,
        );
        let versions = db.scan("wiki_versions").unwrap();
        let guide = pages
            .iter()
            .find(|r| text(r, "wiki_pages", "title") == "Guide")
            .unwrap();
        check(
            "wiki: same-title page kept as the original",
            versions
                .iter()
                .filter(|r| int(r, "wiki_versions", "page_id") == Some(guide.rowid as i64))
                .count()
                == 1
                && versions.iter().any(|r| text(r, "wiki_versions", "body") == "Original guide."),
            "",
            &mut results,
        );
        let kb_articles = db.scan("kb_articles").unwrap();
        check(
            "KB article imported into the existing project",
            kb_articles.len() == 1
                && text(&kb_articles[0], "kb_articles", "title") == "Redmine KB article"
                && int(&kb_articles[0], "kb_articles", "project_id") == Some(project_id),
            &format!("{} kb articles", kb_articles.len()),
            &mut results,
        );
    }
    check(
        "counts after the merge",
        counts(&data) == (1, 3, 4, 1, 1, 2),
        &format!("{:?}", counts(&data)),
        &mut results,
    );

    // ---- re-run: nothing is duplicated ------------------------------
    let out = run_import(
        &export2,
        &data,
        &["--project-map", "redmineproj=existing"],
    );
    check(
        "mapped re-run exits 0",
        out.status.success(),
        &String::from_utf8_lossy(&out.stderr),
        &mut results,
    );
    let report = fs::read_to_string(export2.join("import-report.json")).unwrap_or_default();
    check(
        "re-run recognises its own issues as existing",
        report.contains("\"issues\":0") && report.contains("\"issues_existing\":2"),
        &report,
        &mut results,
    );
    check(
        "re-run adds nothing",
        counts(&data) == (1, 3, 4, 1, 1, 2),
        &format!("{:?}", counts(&data)),
        &mut results,
    );

    // ---- a later export appends to the renumbered issue -------------
    write(
        &export2.join("projects/redmineproj/issues.json"),
        &redmine_issues(true, true),
    );
    let out = run_import(
        &export2,
        &data,
        &["--project-map", "redmineproj=existing"],
    );
    check(
        "mapped follow-up exits 0",
        out.status.success(),
        &String::from_utf8_lossy(&out.stderr),
        &mut results,
    );
    {
        let db = Db::open(data.join("okuninushi.db")).unwrap();
        let issues = db.scan("issues").unwrap();
        let renumbered = issues
            .iter()
            .find(|r| int(r, "issues", "number") == Some(3))
            .unwrap();
        let journals = db.scan("journals").unwrap();
        check(
            "new journal appended to the renumbered issue",
            journals.len() == 2
                && journals
                    .iter()
                    .all(|r| int(r, "journals", "issue_id") == Some(renumbered.rowid as i64)),
            &format!("{} journals", journals.len()),
            &mut results,
        );
        check(
            "new issue added with its free number",
            issues.len() == 5
                && issues.iter().any(|r| {
                    int(r, "issues", "number") == Some(6)
                        && text(r, "issues", "subject") == "Redmine six"
                }),
            &format!("{} issues", issues.len()),
            &mut results,
        );
    }

    // ---- missing target: skipped with a reason, nothing created -----
    let out = run_import(
        &export2,
        &data,
        &["--project-map", "redmineproj=nosuchproj"],
    );
    check(
        "missing-target run exits 0",
        out.status.success(),
        &String::from_utf8_lossy(&out.stderr),
        &mut results,
    );
    let report = fs::read_to_string(export2.join("import-report.json")).unwrap_or_default();
    check(
        "missing target reported as skipped_error",
        report.contains("skipped_error") && report.contains("does not exist"),
        &report,
        &mut results,
    );
    check(
        "missing target changed nothing",
        counts(&data) == (1, 3, 5, 2, 1, 2),
        &format!("{:?}", counts(&data)),
        &mut results,
    );

    // ---- without the map, the same export still creates its own ----
    let data2 = root.join("data2");
    let out = run_import(&export2, &data2, &[]);
    check(
        "unmapped import exits 0",
        out.status.success(),
        &String::from_utf8_lossy(&out.stderr),
        &mut results,
    );
    {
        let db = Db::open(data2.join("okuninushi.db")).unwrap();
        let projects = db.scan("projects").unwrap();
        let issues = db.scan("issues").unwrap();
        let mut numbers: Vec<i64> = issues
            .iter()
            .filter_map(|r| int(r, "issues", "number"))
            .collect();
        numbers.sort();
        check(
            "unmapped import creates redmineproj with original numbers",
            projects.len() == 1
                && text(&projects[0], "projects", "key") == "redmineproj"
                && numbers == vec![1, 5, 6],
            &format!("{numbers:?}"),
            &mut results,
        );
    }

    let failed = results.iter().filter(|r| !**r).count();
    println!("\n{}/{} checks passed", results.len() - failed, results.len());
    let _ = fs::remove_dir_all(&root);
    assert_eq!(failed, 0, "{failed} project-map checks failed");
}
