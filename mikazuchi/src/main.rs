//! mikazuchi — copy an Okuninushi database from the SQLite era
//! (rusqlite) into an Omoikane file.
//!
//! Usage:
//!   mikazuchi <sqlite-db-path> <omoikane-path> [--force]
//!
//! What it does:
//! - Creates the Omoikane schema (same table/column layout the app
//!   initializes in `okuninushi::db`).
//! - Copies every application table row by row. Because Omoikane assigns
//!   rowids itself, old SQLite `id` values are remapped to the new
//!   rowids and every foreign-key column is rewritten through the
//!   per-table id map (references to rows that no longer exist become
//!   NULL for nullable columns and an error otherwise).
//! - Converts `schema_migrations` rows into `schema_meta` records.
//! - Does NOT copy the FTS5 shadow tables (`search_index*`): the app
//!   rebuilds its search documents on first boot when they are empty.
//! - Verifies per-table row counts (source vs destination) and exits
//!   non-zero on any mismatch.
//!
//! The Git repositories themselves are files on disk and are not part
//! of the database; keep the data directory's `repos/` and
//! `wiki_files/` folders as they are and only swap the database file.

use std::collections::HashMap;
use std::path::Path;
use std::process::ExitCode;

use omoikane::{Column, ColType, Db as OmoikaneDb, Value};
use rusqlite::types::ValueRef;
use rusqlite::Connection;

const I: ColType = ColType::Int;
const F: ColType = ColType::Float;
const T: ColType = ColType::Text;

struct Fk {
    column: &'static str,
    ref_table: &'static str,
    nullable: bool,
}

struct TableSpec {
    name: &'static str,
    /// Columns excluding `id` (the Omoikane rowid), in storage order.
    cols: &'static [(&'static str, ColType)],
    fks: &'static [Fk],
    /// Tables with a composite primary key and no `id` column.
    no_id: bool,
}

const fn fk(column: &'static str, ref_table: &'static str, nullable: bool) -> Fk {
    Fk { column, ref_table, nullable }
}

const TABLES: &[TableSpec] = &[
    TableSpec {
        name: "users",
        cols: &[
            ("login", T), ("display_name", T), ("password_hash", T),
            ("is_admin", I), ("is_ai", I), ("locale", T), ("created_at", I),
        ],
        fks: &[],
        no_id: false,
    },
    TableSpec {
        name: "sessions",
        cols: &[("token_hash", T), ("user_id", I), ("created_at", I), ("expires_at", I)],
        fks: &[fk("user_id", "users", false)],
        no_id: true,
    },
    TableSpec {
        name: "ssh_keys",
        cols: &[("user_id", I), ("name", T), ("public_key", T), ("created_at", I)],
        fks: &[fk("user_id", "users", false)],
        no_id: false,
    },
    TableSpec {
        name: "api_tokens",
        cols: &[("user_id", I), ("name", T), ("token_hash", T), ("created_at", I), ("last_used_at", I)],
        fks: &[fk("user_id", "users", false)],
        no_id: false,
    },
    TableSpec {
        name: "projects",
        cols: &[
            ("key", T), ("name", T), ("description", T), ("owner_id", I),
            ("wip_limit", I), ("ai_merge_allowed", I), ("ai_direct_push_allowed", I),
            ("created_at", I),
        ],
        fks: &[fk("owner_id", "users", false)],
        no_id: false,
    },
    TableSpec {
        name: "project_members",
        cols: &[("project_id", I), ("user_id", I), ("role", T)],
        fks: &[fk("project_id", "projects", false), fk("user_id", "users", false)],
        no_id: true,
    },
    TableSpec {
        name: "repositories",
        cols: &[("project_id", I), ("name", T), ("disk_path", T), ("default_branch", T), ("created_at", I)],
        fks: &[fk("project_id", "projects", false)],
        no_id: false,
    },
    TableSpec {
        name: "trackers",
        cols: &[("name", T), ("position", I)],
        fks: &[],
        no_id: false,
    },
    TableSpec {
        name: "issue_statuses",
        cols: &[("name", T), ("is_closed", I), ("position", I)],
        fks: &[],
        no_id: false,
    },
    TableSpec {
        name: "status_transitions",
        cols: &[("tracker_id", I), ("from_status_id", I), ("to_status_id", I)],
        fks: &[
            fk("tracker_id", "trackers", false),
            fk("from_status_id", "issue_statuses", false),
            fk("to_status_id", "issue_statuses", false),
        ],
        no_id: true,
    },
    TableSpec {
        name: "issues",
        cols: &[
            ("project_id", I), ("number", I), ("tracker_id", I), ("status_id", I),
            ("subject", T), ("description", T), ("author_id", I), ("assignee_id", I),
            ("priority", I), ("start_date", T), ("due_date", T), ("estimated_hours", F),
            ("done_ratio", I), ("parent_issue_id", I), ("created_at", I), ("updated_at", I),
        ],
        fks: &[
            fk("project_id", "projects", false),
            fk("tracker_id", "trackers", false),
            fk("status_id", "issue_statuses", false),
            fk("author_id", "users", false),
            fk("assignee_id", "users", true),
            fk("parent_issue_id", "issues", true),
        ],
        no_id: false,
    },
    TableSpec {
        name: "journals",
        cols: &[("issue_id", I), ("user_id", I), ("comment", T), ("details", T), ("created_at", I)],
        fks: &[fk("issue_id", "issues", false), fk("user_id", "users", false)],
        no_id: false,
    },
    TableSpec {
        name: "issue_commits",
        cols: &[("issue_id", I), ("repository_id", I), ("commit_hash", T)],
        fks: &[fk("issue_id", "issues", false), fk("repository_id", "repositories", false)],
        no_id: true,
    },
    TableSpec {
        name: "time_entries",
        cols: &[
            ("issue_id", I), ("user_id", I), ("spent_on", T), ("hours", F),
            ("activity", T), ("comment", T), ("created_at", I),
        ],
        fks: &[fk("issue_id", "issues", false), fk("user_id", "users", false)],
        no_id: false,
    },
    TableSpec {
        name: "wiki_pages",
        cols: &[
            ("project_id", I), ("title", T), ("parent_id", I), ("current_version", I),
            ("created_by", I), ("created_at", I), ("updated_at", I),
        ],
        fks: &[
            fk("project_id", "projects", false),
            fk("parent_id", "wiki_pages", true),
            fk("created_by", "users", false),
        ],
        no_id: false,
    },
    TableSpec {
        name: "wiki_versions",
        cols: &[
            ("page_id", I), ("version", I), ("body", T), ("author_id", I),
            ("comment", T), ("created_at", I),
        ],
        fks: &[fk("page_id", "wiki_pages", false), fk("author_id", "users", false)],
        no_id: false,
    },
    TableSpec {
        name: "wiki_attachments",
        cols: &[
            ("page_id", I), ("filename", T), ("orig_name", T), ("content_type", T),
            ("size", I), ("uploaded_by", I), ("created_at", I),
        ],
        fks: &[fk("page_id", "wiki_pages", false), fk("uploaded_by", "users", false)],
        no_id: false,
    },
    TableSpec {
        name: "pull_requests",
        cols: &[
            ("repository_id", I), ("number", I), ("source_branch", T), ("target_branch", T),
            ("title", T), ("body", T), ("status", T), ("author_id", I), ("merged_by", I),
            ("merged_at", I), ("merge_method", T), ("created_at", I), ("updated_at", I),
        ],
        fks: &[
            fk("repository_id", "repositories", false),
            fk("author_id", "users", false),
            fk("merged_by", "users", true),
        ],
        no_id: false,
    },
    TableSpec {
        name: "pr_comments",
        cols: &[
            ("pr_id", I), ("user_id", I), ("path", T), ("line", I),
            ("kind", T), ("body", T), ("created_at", I),
        ],
        fks: &[fk("pr_id", "pull_requests", false), fk("user_id", "users", false)],
        no_id: false,
    },
    TableSpec {
        name: "pr_issue_links",
        cols: &[("pr_id", I), ("issue_id", I)],
        fks: &[fk("pr_id", "pull_requests", false), fk("issue_id", "issues", false)],
        no_id: true,
    },
    TableSpec {
        name: "project_plugins",
        cols: &[("project_id", I), ("plugin_id", T), ("enabled", I)],
        fks: &[fk("project_id", "projects", false)],
        no_id: true,
    },
    TableSpec {
        name: "plugin_settings",
        cols: &[("project_id", I), ("plugin_id", T), ("key", T), ("value", T)],
        fks: &[fk("project_id", "projects", false)],
        no_id: true,
    },
    TableSpec {
        name: "plugin_deliveries",
        cols: &[
            ("project_id", I), ("plugin_id", T), ("event", T), ("ok", I),
            ("detail", T), ("created_at", I),
        ],
        fks: &[fk("project_id", "projects", true)],
        no_id: false,
    },
    TableSpec {
        name: "plugin_audit",
        cols: &[
            ("project_id", I), ("plugin_id", T), ("action", T), ("user_id", I),
            ("detail", T), ("created_at", I),
        ],
        fks: &[fk("project_id", "projects", false), fk("user_id", "users", false)],
        no_id: false,
    },
];

const SEARCH_DOCS_COLS: &[(&str, ColType)] = &[
    ("kind", T), ("title", T), ("body", T), ("ref_id", I), ("project_id", I),
];
const SCHEMA_META_COLS: &[(&str, ColType)] = &[("name", T), ("applied_at", I)];

fn sqlite_table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name = ?1",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .map(|c| c > 0)
    .unwrap_or(false)
}

fn convert(v: &ValueRef<'_>, ty: ColType, table: &str, column: &str) -> Result<Value, String> {
    Ok(match (v, ty) {
        (ValueRef::Null, _) => Value::Null,
        (ValueRef::Integer(n), ColType::Int) => Value::Int(*n),
        (ValueRef::Integer(n), ColType::Bool) => Value::Bool(*n != 0),
        (ValueRef::Integer(n), ColType::Float) => Value::Float(*n as f64),
        (ValueRef::Real(x), ColType::Float) => Value::Float(*x),
        (ValueRef::Real(x), ColType::Int) => Value::Int(*x as i64),
        (ValueRef::Text(bytes), ColType::Text) => {
            Value::Text(String::from_utf8_lossy(bytes).into_owned())
        }
        (ValueRef::Text(bytes), ColType::Json) => {
            Value::Json(String::from_utf8_lossy(bytes).into_owned())
        }
        _ => {
            return Err(format!(
                "unsupported value/type combination at {table}.{column}"
            ))
        }
    })
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let force = args.iter().any(|a| a == "--force");
    let positional: Vec<&String> = args.iter().skip(1).filter(|a| !a.starts_with("--")).collect();
    if positional.len() != 2 {
        return Err("usage: mikazuchi <sqlite-db-path> <omoikane-path> [--force]".to_string());
    }
    let src_path = Path::new(positional[0]);
    let dst_path = Path::new(positional[1]);
    if !src_path.exists() {
        return Err(format!("source not found: {}", src_path.display()));
    }
    if dst_path.exists() && !force {
        return Err(format!(
            "destination already exists: {} (pass --force to overwrite)",
            dst_path.display()
        ));
    }
    if dst_path.exists() {
        std::fs::remove_file(dst_path).map_err(|e| e.to_string())?;
    }

    let src = Connection::open_with_flags(
        src_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| e.to_string())?;
    let dst = OmoikaneDb::open(dst_path).map_err(|e| e.to_string())?;

    // Schema: create every application table (mirrors okuninushi::db).
    let existing: std::collections::HashSet<String> = dst.table_names().into_iter().collect();
    let mut all_specs: Vec<(&str, &[(&str, ColType)])> =
        TABLES.iter().map(|t| (t.name, t.cols)).collect();
    all_specs.push(("schema_meta", SCHEMA_META_COLS));
    all_specs.push(("search_docs", SEARCH_DOCS_COLS));
    for (name, cols) in &all_specs {
        if !existing.contains(*name) {
            let columns = cols.iter().map(|(n, ty)| Column::new(*n, *ty)).collect::<Vec<_>>();
            dst.create_table(name, columns).map_err(|e| e.to_string())?;
        }
    }

    // schema_migrations -> schema_meta
    let mut meta_count = 0i64;
    if sqlite_table_exists(&src, "schema_migrations") {
        let mut stmt = src
            .prepare("SELECT name, applied_at FROM schema_migrations ORDER BY name")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (name, applied_at) = row.map_err(|e| e.to_string())?;
            dst.insert("schema_meta", vec![Value::Text(name), Value::Int(applied_at)], "")
                .map_err(|e| e.to_string())?;
            meta_count += 1;
        }
    }

    // Data tables, in dependency order. `maps` holds old id -> new rowid
    // per table for foreign-key translation.
    let mut maps: HashMap<&'static str, HashMap<i64, i64>> = HashMap::new();
    let mut failures = 0usize;
    println!("{:<22} {:>8} {:>8}  {}", "table", "source", "omoikane", "status");
    for spec in TABLES {
        if !sqlite_table_exists(&src, spec.name) {
            println!("{:<22} {:>8} {:>8}  skipped (not in source)", spec.name, 0, 0);
            continue;
        }
        let sql = if spec.no_id {
            format!("SELECT * FROM \"{}\"", spec.name)
        } else {
            format!("SELECT * FROM \"{}\" ORDER BY id", spec.name)
        };
        let mut stmt = src.prepare(&sql).map_err(|e| e.to_string())?;
        let col_names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let mut id_map: HashMap<i64, i64> = HashMap::new();
        let mut src_count = 0i64;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            src_count += 1;
            let mut raw: HashMap<String, Value> = HashMap::new();
            for (idx, name) in col_names.iter().enumerate() {
                let vref = row.get_ref(idx).map_err(|e| e.to_string())?;
                let ty = if name == "id" {
                    ColType::Int
                } else {
                    spec.cols
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, t)| *t)
                        .unwrap_or(ColType::Text)
                };
                raw.insert(name.clone(), convert(&vref, ty, spec.name, name)?);
            }
            // Foreign-key translation.
            for fk in spec.fks {
                if let Some(Value::Int(old)) = raw.get(fk.column).cloned() {
                    let mapped = maps
                        .get(fk.ref_table)
                        .and_then(|m| m.get(&old))
                        .copied();
                    match mapped {
                        Some(new_id) => {
                            raw.insert(fk.column.to_string(), Value::Int(new_id));
                        }
                        None => {
                            if fk.nullable {
                                raw.insert(fk.column.to_string(), Value::Null);
                            } else {
                                return Err(format!(
                                    "{}.{} references missing {} id {}",
                                    spec.name, fk.column, fk.ref_table, old
                                ));
                            }
                        }
                    }
                }
            }
            let values: Vec<Value> = spec
                .cols
                .iter()
                .map(|(n, _)| raw.get(*n).cloned().unwrap_or(Value::Null))
                .collect();
            let new_rowid = dst
                .insert(spec.name, values, "")
                .map_err(|e| e.to_string())?;
            if !spec.no_id {
                if let Some(Value::Int(old_id)) = raw.get("id") {
                    id_map.insert(*old_id, new_rowid as i64);
                }
            }
        }
        maps.insert(spec.name, id_map);
        let dst_count = dst.row_count(spec.name).map_err(|e| e.to_string())? as i64;
        let ok = src_count == dst_count;
        if !ok {
            failures += 1;
        }
        println!(
            "{:<22} {:>8} {:>8}  {}",
            spec.name,
            src_count,
            dst_count,
            if ok { "OK" } else { "MISMATCH" }
        );
    }
    // schema_meta count check.
    let meta_dst = dst.row_count("schema_meta").map_err(|e| e.to_string())? as i64;
    let meta_ok = meta_count == meta_dst;
    if !meta_ok {
        failures += 1;
    }
    println!(
        "{:<22} {:>8} {:>8}  {}",
        "schema_meta",
        meta_count,
        meta_dst,
        if meta_ok { "OK" } else { "MISMATCH" }
    );

    if failures > 0 {
        return Err(format!("{failures} table(s) failed the count check"));
    }
    println!("migration complete: all counts match");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}
