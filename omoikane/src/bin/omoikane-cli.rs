//! Minimal command-line front-end for Omoikane, for manual checks and demos.
//!
//! Usage:
//!   omoikane-cli <dbfile> tables
//!   omoikane-cli <dbfile> create-table <name> <col>:<type> [<col>:<type> ...]
//!        types: int | float | text | bool | timestamp | json | vector(N)
//!   omoikane-cli <dbfile> insert <table> [--attrs <json>] <value> ...
//!   omoikane-cli <dbfile> update <table> <rowid> [--attrs <json>] <value> ...
//!   omoikane-cli <dbfile> patch <table> <rowid> <col>=<value> ...
//!        [--attrs <json>] [--merge-attrs <json>]
//!   omoikane-cli <dbfile> get <table> <rowid>
//!   omoikane-cli <dbfile> delete <table> <rowid>
//!   omoikane-cli <dbfile> scan <table>
//!   omoikane-cli <dbfile> query '<sql>'
//!   omoikane-cli <dbfile> search <table> <words...>
//!   omoikane-cli <dbfile> vsearch <table> <column> <v1,v2,...> [k]
//!   omoikane-cli <dbfile> create-index <table> <column>
//!   omoikane-cli <dbfile> drop-index <table> <column>
//!   omoikane-cli <dbfile> indexes <table>
//!   omoikane-cli <dbfile> journal [--since <seq>] [--table <name>]
//!   omoikane-cli <dbfile> journal-info
//!   omoikane-cli <dbfile> journal-archive
//!   omoikane-cli <dbfile> compact
//!   omoikane-cli <dbfile> backup <out-file>
//!   omoikane-cli <dbfile> restore <backup-file> --yes
//!
//! Values are written as <type>:<literal>, e.g.
//!   int:42  float:1.5  text:hello  bool:true  ts:1700000000000000
//!   json:{"a":1}  vec:0.1,0.2,0.3  null:

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use omoikane::{ColType, Column, Crc32, Db, Patch, Row, StatementResult, Value};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprint!("{USAGE}");
        return ExitCode::FAILURE;
    }
    // backup / restore manage their own opens (restore must validate
    // the backup *before* anything touches the target file), so they
    // bypass the generic open below.
    if args[1] == "backup" || args[1] == "restore" {
        let result = if args[1] == "backup" {
            cmd_backup(&args[0], &args[2..])
        } else {
            cmd_restore(&args[0], &args[2..])
        };
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("error: {msg}");
                ExitCode::FAILURE
            }
        };
    }
    let db = match Db::open(&args[0]) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: cannot open {}: {e}", args[0]);
            return ExitCode::FAILURE;
        }
    };
    match run(&db, &args[1], &args[2..]) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

const USAGE: &str = "\
usage: omoikane-cli <dbfile> <command> [args]

commands:
  tables
  create-table <name> <col>:<type>...   types: int float text bool timestamp json vector(N)
  insert <table> [--attrs <json>] <value>...
  update <table> <rowid> [--attrs <json>] <value>...
  patch <table> <rowid> <col>=<value>... [--attrs <json>] [--merge-attrs <json>]
  get <table> <rowid>
  delete <table> <rowid>
  scan <table>
  query '<sql>'                          SELECT/INSERT/UPDATE/DELETE of the SQL subset
  search <table> <words...>              full-text search
  vsearch <table> <column> <v1,v2,...> [k]   vector similarity search
  create-index <table> <column>
  drop-index <table> <column>
  indexes <table>
  journal [--since <seq>] [--table <name>]   change journal
  journal-info                           journal storage state (entries,
                                         resident bytes, segment files)
  journal-archive                        archive resident journal entries
                                         into segment files now
  compact
  backup <out-file>                      export a standalone copy of this
                                         database (data + full journal in
                                         one file) to a backup file
  restore <backup-file> --yes            replace this database with a backup
                                         (validated by full replay first;
                                         the current database is kept
                                         alongside as
                                         <dbfile>.pre-restore-<unix>)

values are <type>:<literal>, e.g. int:42 text:hello float:1.5 bool:true
  ts:1700000000000000 json:{\"a\":1} vec:0.1,0.2,0.3 null:
";

// ---- backup / restore -------------------------------------------------
//
// A backup is a standalone export of the database (written by
// `Db::export_standalone`): live data plus the full retained change
// journal in a single file, so journal entries archived into
// segment files are not lost. The format is self-validating (every
// record carries a CRC32), so restore replays the candidate file
// end to end before it is allowed to replace the target. Files are
// published via a temp file + fsync + rename in the destination
// directory, so a crash never leaves a half-written file under the
// final name.

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Stream a whole file through CRC-32; returns (size, crc32).
fn file_crc32(path: &Path) -> Result<(u64, u32), String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Crc32::new();
    let mut buf = [0u8; 64 * 1024];
    let mut size: u64 = 0;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((size, hasher.finish()))
}

/// Copy `src` to `dst` atomically (temp file in dst's directory,
/// fsync, rename). Returns the number of bytes copied.
fn copy_file_atomic(src: &Path, dst: &Path) -> Result<u64, String> {
    let parent = dst.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(p) = parent {
        std::fs::create_dir_all(p).map_err(|e| format!("create dir {}: {e}", p.display()))?;
    }
    let mut tmp_os = dst.as_os_str().to_owned();
    tmp_os.push(format!(".tmp-{}", std::process::id()));
    let tmp = PathBuf::from(tmp_os);
    let copied = (|| -> Result<u64, String> {
        let mut inp = std::fs::File::open(src)
            .map_err(|e| format!("open {}: {e}", src.display()))?;
        let mut out = std::fs::File::create(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        let n = std::io::copy(&mut inp, &mut out)
            .map_err(|e| format!("copy {} -> {}: {e}", src.display(), tmp.display()))?;
        out.sync_all()
            .map_err(|e| format!("sync {}: {e}", tmp.display()))?;
        Ok(n)
    })();
    match copied {
        Ok(n) => {
            std::fs::rename(&tmp, dst).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("rename {} -> {}: {e}", tmp.display(), dst.display())
            })?;
            Ok(n)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Best-effort fsync of a directory so a rename inside it is durable.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(f) = std::fs::File::open(dir) {
            let _ = f.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

fn cmd_backup(db_path: &str, args: &[String]) -> Result<(), String> {
    let out = args
        .first()
        .ok_or("usage: omoikane-cli <dbfile> backup <out-file>")?;
    let src = Path::new(db_path);
    let dst = Path::new(out);
    if same_file(src, dst) {
        return Err("backup destination is the database file itself".into());
    }
    if !src.exists() {
        return Err(format!("database file does not exist: {db_path}"));
    }
    // Export a standalone single-file copy through the engine: the
    // change journal may live in segment files next to the database,
    // which a plain byte copy of the main file would silently lose.
    // The export carries the full retained journal as ordinary
    // journal records, so the backup is one self-contained file that
    // restores exactly like before.
    let db = Db::open(src).map_err(|e| format!("cannot open {db_path}: {e}"))?;
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    db.export_standalone(dst)
        .map_err(|e| format!("export {db_path}: {e}"))?;
    drop(db);
    let (n, crc) = file_crc32(dst)?;
    println!("backed up {db_path} -> {out} ({n} bytes, crc32 {crc:08x})");
    Ok(())
}

fn cmd_restore(db_path: &str, args: &[String]) -> Result<(), String> {
    let mut backup: Option<&String> = None;
    let mut yes = false;
    for a in args {
        match a.as_str() {
            "--yes" => yes = true,
            other if other.starts_with("--") => {
                return Err(format!("unknown restore option: {other}"));
            }
            _ => {
                if backup.is_some() {
                    return Err(format!("unexpected extra argument: {a}"));
                }
                backup = Some(a);
            }
        }
    }
    let backup = backup.ok_or("usage: omoikane-cli <dbfile> restore <backup-file> --yes")?;
    if !yes {
        return Err(
            "restore replaces the database file; re-run with --yes if you really mean it"
                .into(),
        );
    }
    let target = Path::new(db_path);
    let source = Path::new(backup);
    if !source.exists() {
        return Err(format!("backup file does not exist: {backup}"));
    }
    if same_file(source, target) {
        return Err("backup file is the database file itself".into());
    }
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir).map_err(|e| format!("create dir {}: {e}", dir.display()))?;

    // Stage the candidate next to the target and validate it by a
    // full replay *before* the target is touched. Db::open truncates
    // a torn tail, so if the staged file shrinks during validation
    // the backup is damaged and the restore is refused.
    let staged = dir.join(format!(
        ".omoikane-restore-staging-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&staged);
    let result = (|| -> Result<u64, String> {
        let want = copy_file_atomic(source, &staged)?;
        {
            let _db = Db::open(&staged)
                .map_err(|e| format!("backup does not replay cleanly: {e}"))?;
        }
        let got = std::fs::metadata(&staged)
            .map_err(|e| format!("stat {}: {e}", staged.display()))?
            .len();
        if got != want {
            return Err(format!(
                "backup is damaged: replay recovered only {got} of {want} bytes \
                 (torn or corrupt tail); refusing to restore"
            ));
        }
        Ok(want)
    })();
    let size = match result {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
    };

    // Keep the current database alongside as a pre-restore copy.
    // Export through the engine so the copy includes journal
    // entries archived in segment files; if the current database
    // cannot be opened, fall back to a plain byte copy of the main
    // file (data intact, archived journal possibly incomplete).
    if target.exists() {
        let keep = PathBuf::from(format!(
            "{}.pre-restore-{}",
            target.display(),
            now_unix()
        ));
        let exported = Db::open(target)
            .and_then(|db| db.export_standalone(&keep))
            .is_ok();
        if !exported {
            copy_file_atomic(target, &keep)?;
        }
        println!("current database kept at {}", keep.display());
    }
    std::fs::rename(&staged, target).map_err(|e| {
        format!(
            "rename {} -> {}: {e}",
            staged.display(),
            target.display()
        )
    })?;
    sync_dir(&dir);
    let (_, crc) = file_crc32(target)?;
    println!("restored {backup} -> {db_path} ({size} bytes, crc32 {crc:08x})");
    Ok(())
}

fn run(db: &Db, cmd: &str, args: &[String]) -> Result<(), String> {
    match cmd {
        "tables" => {
            for name in db.table_names() {
                let schema = db.schema(&name).unwrap_or_default();
                let cols: Vec<String> = schema
                    .iter()
                    .map(|c| format!("{}:{}", c.name, c.ty.name()))
                    .collect();
                let count = db.row_count(&name).map_err(|e| e.to_string())?;
                println!("{name} ({count} rows): {}", cols.join(", "));
            }
            Ok(())
        }
        "create-table" => {
            let name = args.first().ok_or("missing table name")?;
            if args.len() < 2 {
                return Err("create-table needs at least one column".into());
            }
            let mut columns = Vec::new();
            for spec in &args[1..] {
                columns.push(parse_column(spec)?);
            }
            db.create_table(name, columns).map_err(|e| e.to_string())?;
            println!("created table {name}");
            Ok(())
        }
        "insert" => {
            let table = args.first().ok_or("missing table name")?;
            let (attrs, values) = parse_row_args(&args[1..])?;
            let rowid = db
                .insert(table, values, &attrs)
                .map_err(|e| e.to_string())?;
            println!("inserted rowid {rowid}");
            Ok(())
        }
        "update" => {
            let table = args.first().ok_or("missing table name")?;
            let rowid: u64 = args
                .get(1)
                .ok_or("missing rowid")?
                .parse()
                .map_err(|_| "rowid must be a number".to_string())?;
            let (attrs, values) = parse_row_args(&args[2..])?;
            let done = db
                .update(table, rowid, values, &attrs)
                .map_err(|e| e.to_string())?;
            println!("{}", if done { "updated" } else { "no such row" });
            Ok(())
        }
        "get" => {
            let table = args.first().ok_or("missing table name")?;
            let rowid: u64 = args
                .get(1)
                .ok_or("missing rowid")?
                .parse()
                .map_err(|_| "rowid must be a number".to_string())?;
            match db.get(table, rowid).map_err(|e| e.to_string())? {
                Some(row) => println!("{}", format_row(&row)),
                None => println!("no such row"),
            }
            Ok(())
        }
        "delete" => {
            let table = args.first().ok_or("missing table name")?;
            let rowid: u64 = args
                .get(1)
                .ok_or("missing rowid")?
                .parse()
                .map_err(|_| "rowid must be a number".to_string())?;
            let done = db.delete(table, rowid).map_err(|e| e.to_string())?;
            println!("{}", if done { "deleted" } else { "no such row" });
            Ok(())
        }
        "scan" => {
            let table = args.first().ok_or("missing table name")?;
            for row in db.scan(table).map_err(|e| e.to_string())? {
                println!("{}", format_row(&row));
            }
            Ok(())
        }
        "patch" => {
            let table = args.first().ok_or("missing table name")?;
            let rowid: u64 = args
                .get(1)
                .ok_or("missing rowid")?
                .parse()
                .map_err(|_| "rowid must be a number".to_string())?;
            let mut patch = Patch::new();
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--attrs" => {
                        patch.attrs = Some(
                            args.get(i + 1)
                                .ok_or("--attrs needs a JSON argument")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "--merge-attrs" => {
                        patch.merge_attrs = Some(
                            args.get(i + 1)
                                .ok_or("--merge-attrs needs a JSON argument")?
                                .clone(),
                        );
                        i += 2;
                    }
                    spec => {
                        let (col, val) = spec
                            .split_once('=')
                            .ok_or_else(|| format!("bad assignment (want col=value): {spec}"))?;
                        patch.set.push((col.to_string(), parse_value(val)?));
                        i += 1;
                    }
                }
            }
            let done = db
                .update_partial(table, rowid, &patch)
                .map_err(|e| e.to_string())?;
            println!("{}", if done { "patched" } else { "no such row" });
            Ok(())
        }
        "query" => {
            let sql = args.first().ok_or("missing SQL")?;
            match db.execute_sql(sql).map_err(|e| e.to_string())? {
                StatementResult::Rows(rows) => {
                    println!("{}", rows.columns.join(" | "));
                    for row in rows.rows.iter() {
                        let id = row
                            .rowid
                            .map(|r| format!("#{r}"))
                            .unwrap_or_else(|| "-".to_string());
                        let values: Vec<String> =
                            row.values.iter().map(format_value).collect();
                        println!("{id} ({})", values.join(", "));
                    }
                }
                StatementResult::Inserted(ids) => {
                    println!(
                        "inserted rowids: {}",
                        ids.iter()
                            .map(|i| i.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                StatementResult::Affected(n) => println!("affected {n}"),
            }
            Ok(())
        }
        "search" => {
            let table = args.first().ok_or("missing table name")?;
            if args.len() < 2 {
                return Err("search needs a query".into());
            }
            let query = args[1..].join(" ");
            for hit in db
                .full_text_search(table, &query, None)
                .map_err(|e| e.to_string())?
            {
                println!("[{:.3}] {}", hit.score, format_row(&hit.row));
            }
            Ok(())
        }
        "vsearch" => {
            let table = args.first().ok_or("missing table name")?;
            let column = args.get(1).ok_or("missing column")?;
            let spec = args.get(2).ok_or("missing vector")?;
            let mut query = Vec::new();
            for part in spec.split(',') {
                query.push(
                    part.parse::<f32>()
                        .map_err(|_| format!("bad vector element in: {spec}"))?,
                );
            }
            let k: usize = match args.get(3) {
                Some(s) => s.parse().map_err(|_| "k must be a number".to_string())?,
                None => 10,
            };
            for hit in db
                .vector_search(table, column, &query, k)
                .map_err(|e| e.to_string())?
            {
                println!("[{:.4}] {}", hit.score, format_row(&hit.row));
            }
            Ok(())
        }
        "create-index" => {
            let table = args.first().ok_or("missing table name")?;
            let column = args.get(1).ok_or("missing column")?;
            db.create_index(table, column).map_err(|e| e.to_string())?;
            println!("index on {table}.{column} ready");
            Ok(())
        }
        "drop-index" => {
            let table = args.first().ok_or("missing table name")?;
            let column = args.get(1).ok_or("missing column")?;
            let done = db.drop_index(table, column).map_err(|e| e.to_string())?;
            println!("{}", if done { "dropped" } else { "no such index" });
            Ok(())
        }
        "indexes" => {
            let table = args.first().ok_or("missing table name")?;
            for col in db.indexes(table).map_err(|e| e.to_string())? {
                println!("{col}");
            }
            Ok(())
        }
        "journal" => {
            let mut since: u64 = 0;
            let mut table: Option<String> = None;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--since" => {
                        since = args
                            .get(i + 1)
                            .ok_or("--since needs a number")?
                            .parse()
                            .map_err(|_| "--since must be a number".to_string())?;
                        i += 2;
                    }
                    "--table" => {
                        table = Some(args.get(i + 1).ok_or("--table needs a name")?.clone());
                        i += 2;
                    }
                    other => return Err(format!("unknown journal option: {other}")),
                }
            }
            for e in db.journal_since(since, None) {
                if let Some(t) = &table {
                    if e.table != *t {
                        continue;
                    }
                }
                let op = match e.op {
                    omoikane::JournalOp::Insert => "insert",
                    omoikane::JournalOp::Update => "update",
                    omoikane::JournalOp::Delete => "delete",
                };
                let before = e
                    .before
                    .as_ref()
                    .map(format_row)
                    .unwrap_or_else(|| "-".to_string());
                let after = e
                    .after
                    .as_ref()
                    .map(format_row)
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "seq {} ts {} {} {}#{}{}: {} -> {}",
                    e.seq,
                    e.ts_micros,
                    op,
                    e.table,
                    e.rowid,
                    if e.ai { " [ai]" } else { "" },
                    before,
                    after
                );
            }
            Ok(())
        }
        "journal-info" => {
            let info = db.journal_info();
            println!(
                "entries {}  resident-in-main {} bytes  segments {}",
                info.entries,
                info.resident_bytes,
                info.segments.len()
            );
            for s in info.segments {
                println!(
                    "  {} seq {}..{}  {}",
                    if s.ai { "ai    " } else { "normal" },
                    s.first_seq,
                    s.last_seq,
                    s.path.display()
                );
            }
            Ok(())
        }
        "journal-archive" => {
            db.archive_journal().map_err(|e| e.to_string())?;
            let info = db.journal_info();
            println!(
                "archived: {} entries retained, {} segment files",
                info.entries,
                info.segments.len()
            );
            Ok(())
        }
        "compact" => {
            db.compact().map_err(|e| e.to_string())?;
            println!("compacted");
            Ok(())
        }
        other => Err(format!("unknown command: {other}\n{USAGE}")),
    }
}

fn parse_column(spec: &str) -> Result<Column, String> {
    let (name, ty) = spec
        .split_once(':')
        .ok_or_else(|| format!("bad column spec (want name:type): {spec}"))?;
    let ty = match ty {
        "int" => ColType::Int,
        "float" => ColType::Float,
        "text" => ColType::Text,
        "bool" => ColType::Bool,
        "timestamp" | "ts" => ColType::Timestamp,
        "json" => ColType::Json,
        _ if ty.starts_with("vector(") && ty.ends_with(')') => {
            let dim: u32 = ty[7..ty.len() - 1]
                .parse()
                .map_err(|_| format!("bad vector dimension in: {spec}"))?;
            ColType::Vector(dim)
        }
        _ => return Err(format!("unknown column type in: {spec}")),
    };
    Ok(Column::new(name, ty))
}

/// Split `[--attrs <json>] <value>...` into the attrs string and values.
fn parse_row_args(args: &[String]) -> Result<(String, Vec<Value>), String> {
    let mut attrs = "{}".to_string();
    let mut values = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--attrs" {
            attrs = args
                .get(i + 1)
                .ok_or("--attrs needs a JSON argument")?
                .clone();
            i += 2;
        } else {
            values.push(parse_value(&args[i])?);
            i += 1;
        }
    }
    Ok((attrs, values))
}

fn parse_value(tok: &str) -> Result<Value, String> {
    let (ty, rest) = tok
        .split_once(':')
        .ok_or_else(|| format!("bad value (want type:literal): {tok}"))?;
    match ty {
        "int" => rest
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|_| format!("bad int literal: {tok}")),
        "float" => rest
            .parse::<f64>()
            .map(Value::Float)
            .map_err(|_| format!("bad float literal: {tok}")),
        "text" => Ok(Value::Text(rest.to_string())),
        "bool" => match rest {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(format!("bad bool literal: {tok}")),
        },
        "ts" | "timestamp" => rest
            .parse::<i64>()
            .map(Value::Timestamp)
            .map_err(|_| format!("bad timestamp literal: {tok}")),
        "json" => Ok(Value::Json(rest.to_string())),
        "vec" | "vector" => {
            let mut v = Vec::new();
            for part in rest.split(',') {
                v.push(
                    part.parse::<f32>()
                        .map_err(|_| format!("bad vector element in: {tok}"))?,
                );
            }
            Ok(Value::Vector(v))
        }
        "null" => Ok(Value::Null),
        _ => Err(format!("unknown value type in: {tok}")),
    }
}

fn format_value(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(x) => x.to_string(),
        Value::Text(s) => format!("\"{s}\""),
        Value::Bool(b) => b.to_string(),
        Value::Timestamp(t) => format!("ts:{t}"),
        Value::Json(s) => s.clone(),
        Value::Vector(v) => {
            let parts: Vec<String> = v.iter().map(|x| x.to_string()).collect();
            format!("vec[{}]", parts.join(", "))
        }
    }
}

fn format_row(row: &Row) -> String {
    let values: Vec<String> = row.values.iter().map(format_value).collect();
    format!("#{} ({}) attrs={}", row.rowid, values.join(", "), row.attrs)
}
