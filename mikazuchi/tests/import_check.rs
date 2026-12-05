//! Integration tests for the `mikazuchi-dumpimport` binary: run it on the
//! hand-written fixtures under `tests/fixtures/` and verify the
//! resulting Omoikane files with the omoikane crate itself.
//!
//! Run with: `cargo test` in the mikazuchi crate directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use omoikane::{ColType, Db, Value};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mikazuchi-dumpimport-test-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mikazuchi-dumpimport"))
        .args(args)
        .output()
        .unwrap()
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn col_types(db: &Db, table: &str) -> Vec<ColType> {
    db.schema(table)
        .unwrap()
        .iter()
        .map(|c| c.ty.clone())
        .collect()
}

#[test]
fn pg_dump_import() {
    let dir = temp_dir("pg");
    let out = dir.join("imported.omoikane");
    let res = run(&[
        "pgdump",
        fixture("pg_dump.sql").to_str().unwrap(),
        out.to_str().unwrap(),
    ]);
    assert!(
        res.status.success(),
        "mikazuchi-dumpimport failed: {}",
        stderr_of(&res)
    );
    let err = stderr_of(&res);
    // Unsupported types warn and are imported as text.
    assert!(err.contains("bytea"), "bytea warning missing: {err}");
    assert!(err.contains("array"), "array warning missing: {err}");
    assert!(err.contains("precision"), "numeric precision warning missing: {err}");
    // Regression: the newline ending the COPY header line must not
    // be read back as an empty data row (bogus "row has 1 values"
    // warning, once per COPY table).
    assert!(!err.contains("row has"), "bogus COPY row warning: {err}");
    assert!(!err.contains("row skipped"), "bogus COPY row warning: {err}");

    let db = Db::open(&out).unwrap();
    let mut tables = db.table_names();
    tables.sort();
    assert_eq!(tables, vec!["posts".to_string(), "users".to_string()]);

    assert_eq!(
        col_types(&db, "users"),
        vec![
            ColType::Int,       // id
            ColType::Text,      // name
            ColType::Text,      // bio
            ColType::Int,       // age (smallint)
            ColType::Float,     // balance (numeric)
            ColType::Bool,      // active
            ColType::Timestamp, // created_at (timestamptz)
            ColType::Timestamp, // updated_at
            ColType::Timestamp, // birthday (date)
            ColType::Json,      // prefs (jsonb)
            ColType::Text,      // avatar (bytea -> text)
            ColType::Text,      // tags (text[] -> text)
            ColType::Float,     // score (double precision)
            ColType::Text,      // uid (uuid -> text)
            ColType::Text,      // mood (custom type -> text)
        ]
    );
    assert_eq!(db.row_count("users").unwrap(), 2);

    let rows = db.scan("users").unwrap();
    let r1 = &rows[0].values;
    assert_eq!(r1[0], Value::Int(1));
    assert_eq!(r1[1], Value::Text("Alice".into()));
    // COPY escape \n becomes a real newline.
    assert_eq!(r1[2], Value::Text("Line one\nLine two".into()));
    assert_eq!(r1[3], Value::Int(30));
    assert_eq!(r1[4], Value::Float(1234.50));
    assert_eq!(r1[5], Value::Bool(true));
    // 2024-01-15 10:30:00+09:00 == 1705282200 s UTC.
    assert_eq!(r1[6], Value::Timestamp(1_705_282_200_000_000));
    // Naive timestamp is read as UTC: 2024-01-15 10:30:00 == 1705314600 s.
    assert_eq!(r1[7], Value::Timestamp(1_705_314_600_000_000));
    // 1990-05-20 00:00:00 UTC == 643161600 s.
    assert_eq!(r1[8], Value::Timestamp(643_161_600_000_000));
    assert_eq!(r1[9], Value::Json("{\"theme\": \"dark\"}".into()));
    assert_eq!(r1[10], Value::Text("\\x89504e47".into()));
    assert_eq!(r1[11], Value::Text("{reading,coding}".into()));
    assert_eq!(r1[12], Value::Float(98.5));
    assert_eq!(
        r1[13],
        Value::Text("550e8400-e29b-41d4-a716-446655440000".into())
    );
    assert_eq!(r1[14], Value::Text("happy".into()));

    let r2 = &rows[1].values;
    assert_eq!(r2[1], Value::Text("Bob".into()));
    assert_eq!(r2[2], Value::Null); // \N
    assert_eq!(r2[3], Value::Null); // \N
    assert_eq!(r2[4], Value::Float(-0.01));
    assert_eq!(r2[5], Value::Bool(false));
    // 2023-12-31 23:59:59+00 == 1704067199 s.
    assert_eq!(r2[6], Value::Timestamp(1_704_067_199_000_000));
    assert_eq!(r2[9], Value::Json("[1, 2, 3]".into()));
    assert_eq!(r2[11], Value::Text("{}".into()));
    assert_eq!(r2[12], Value::Null);

    assert_eq!(db.row_count("posts").unwrap(), 3);
    let posts = db.scan("posts").unwrap();
    // First INSERT listed its columns in a different order.
    let p1 = &posts[0].values;
    assert_eq!(p1[0], Value::Int(10));
    assert_eq!(p1[1], Value::Int(1));
    assert_eq!(p1[2], Value::Text("Hello".into()));
    // '2024-02-29'::date == 1709164800 s.
    assert_eq!(p1[3], Value::Timestamp(1_709_164_800_000_000));
    assert_eq!(p1[4], Value::Text("it's fine".into()));
    // E-string escape becomes a real newline.
    let p2 = &posts[1].values;
    assert_eq!(p2[2], Value::Text("First line\nSecond line".into()));
    assert_eq!(p2[3], Value::Timestamp(1_704_067_200_000_000));
    assert_eq!(p2[4], Value::Null);
}

#[test]
fn pg_dump17_import() {
    // A fixture shaped like real pg_dump 17 output: \restrict /
    // \unrestrict meta-command lines around the dump and COPY data
    // blocks for both tables. Regression test for the false
    // "row has 1 values ... row skipped" warning that used to fire
    // once per COPY table (the header line's trailing newline was
    // consumed as an empty first data row).
    let dir = temp_dir("pg17");
    let out = dir.join("imported.omoikane");
    let res = run(&[
        "pgdump",
        fixture("pg_dump17.sql").to_str().unwrap(),
        out.to_str().unwrap(),
    ]);
    assert!(
        res.status.success(),
        "mikazuchi-dumpimport failed: {}",
        stderr_of(&res)
    );
    let err = stderr_of(&res);
    assert!(!err.contains("row has"), "bogus COPY row warning: {err}");
    assert!(!err.contains("row skipped"), "bogus COPY row warning: {err}");
    assert!(
        !err.contains("unrecognized statement"),
        "meta-command lines must be skipped silently: {err}"
    );

    let db = Db::open(&out).unwrap();
    let mut tables = db.table_names();
    tables.sort();
    assert_eq!(tables, vec!["items".to_string(), "tags".to_string()]);
    assert_eq!(db.row_count("items").unwrap(), 2);
    assert_eq!(db.row_count("tags").unwrap(), 3);

    let items = db.scan("items").unwrap();
    let r1 = &items[0].values;
    assert_eq!(r1[0], Value::Int(1));
    assert_eq!(r1[1], Value::Text("りんご".into()));
    assert_eq!(r1[2], Value::Float(120.50));
    // 2024-03-01 09:00:00+09:00 == 2024-03-01 00:00:00 UTC == 1709251200 s.
    assert_eq!(r1[3], Value::Timestamp(1_709_251_200_000_000));
    let r2 = &items[1].values;
    assert_eq!(r2[1], Value::Text("みかん".into()));
    assert_eq!(r2[2], Value::Null); // \N

    let tags = db.scan("tags").unwrap();
    assert_eq!(tags[0].values[2], Value::Text("果物".into()));
    assert_eq!(tags[1].values[2], Value::Text("セール".into()));
    assert_eq!(tags[2].values[0], Value::Int(12));
}

#[test]
fn mysql_dump_import() {
    let dir = temp_dir("mysql");
    let out = dir.join("imported.omoikane");
    let res = run(&[
        "mysqldump",
        fixture("mysql_dump.sql").to_str().unwrap(),
        out.to_str().unwrap(),
    ]);
    assert!(
        res.status.success(),
        "mikazuchi-dumpimport failed: {}",
        stderr_of(&res)
    );
    let err = stderr_of(&res);
    assert!(err.contains("blob"), "blob warning missing: {err}");

    let db = Db::open(&out).unwrap();
    assert_eq!(db.table_names(), vec!["users".to_string()]);
    assert_eq!(
        col_types(&db, "users"),
        vec![
            ColType::Int,       // id int(11)
            ColType::Text,      // name varchar
            ColType::Bool,      // admin tinyint(1)
            ColType::Int,       // level tinyint(4)
            ColType::Float,     // price decimal
            ColType::Timestamp, // created_at datetime
            ColType::Timestamp, // birth date
            ColType::Text,      // alarm time -> text
            ColType::Json,      // meta json
            ColType::Text,      // data blob -> text
            ColType::Text,      // status enum -> text
        ]
    );
    assert_eq!(db.row_count("users").unwrap(), 2);
    let rows = db.scan("users").unwrap();
    let r1 = &rows[0].values;
    assert_eq!(r1[0], Value::Int(1));
    assert_eq!(r1[1], Value::Text("Alice".into()));
    assert_eq!(r1[2], Value::Bool(true));
    assert_eq!(r1[3], Value::Int(3));
    assert_eq!(r1[4], Value::Float(19.99));
    assert_eq!(r1[5], Value::Timestamp(1_705_314_600_000_000));
    assert_eq!(r1[6], Value::Timestamp(643_161_600_000_000));
    assert_eq!(r1[7], Value::Text("07:30:00".into()));
    assert_eq!(r1[8], Value::Json("{\"a\": 1}".into()));
    // Hex literal lands as "0x..." text in the textified blob column.
    assert_eq!(r1[9], Value::Text("0xDEADBEEF".into()));
    assert_eq!(r1[10], Value::Text("high".into()));

    let r2 = &rows[1].values;
    // MySQL backslash escape in a string literal.
    assert_eq!(r2[1], Value::Text("It's Bob".into()));
    assert_eq!(r2[2], Value::Bool(false));
    assert_eq!(r2[3], Value::Null);
    assert_eq!(r2[4], Value::Null);
    assert_eq!(r2[5], Value::Timestamp(1_704_067_199_000_000));
}

#[test]
fn csv_import_with_columns() {
    let dir = temp_dir("csv");
    let out = dir.join("people.omoikane");
    let res = run(&[
        "csv",
        fixture("people.csv").to_str().unwrap(),
        out.to_str().unwrap(),
        "--table",
        "people",
        "--columns",
        "id:int,name:text,score:float,joined:timestamp,note:text",
    ]);
    assert!(
        res.status.success(),
        "mikazuchi-dumpimport failed: {}",
        stderr_of(&res)
    );
    // The short row (4,Dave) is skipped with a warning.
    assert!(stderr_of(&res).contains("fields"), "{}", stderr_of(&res));

    let db = Db::open(&out).unwrap();
    assert_eq!(
        col_types(&db, "people"),
        vec![
            ColType::Int,
            ColType::Text,
            ColType::Float,
            ColType::Timestamp,
            ColType::Text,
        ]
    );
    assert_eq!(db.row_count("people").unwrap(), 3);
    let rows = db.scan("people").unwrap();
    let r1 = &rows[0].values;
    assert_eq!(r1[0], Value::Int(1));
    assert_eq!(r1[1], Value::Text("Alice".into()));
    assert_eq!(r1[2], Value::Float(98.5));
    assert_eq!(r1[3], Value::Timestamp(1_705_314_600_000_000));
    assert_eq!(r1[4], Value::Text("Hello, world".into()));
    let r2 = &rows[1].values;
    assert_eq!(r2[1], Value::Text("Bob \"B\" Smith".into()));
    assert_eq!(r2[2], Value::Null); // unquoted empty field
    assert_eq!(r2[3], Value::Timestamp(1_704_067_200_000_000));
    // Embedded newline inside a quoted field.
    assert_eq!(r2[4], Value::Text("multi\nline note".into()));
    let r3 = &rows[2].values;
    assert_eq!(r3[2], Value::Float(75.0));
    assert_eq!(r3[3], Value::Null);
    assert_eq!(r3[4], Value::Null);
}

#[test]
fn csv_import_all_text_without_columns() {
    let dir = temp_dir("csvtext");
    let out = dir.join("people.omoikane");
    let res = run(&[
        "csv",
        fixture("people.csv").to_str().unwrap(),
        out.to_str().unwrap(),
        "--table",
        "people",
    ]);
    assert!(
        res.status.success(),
        "mikazuchi-dumpimport failed: {}",
        stderr_of(&res)
    );
    let db = Db::open(&out).unwrap();
    assert!(col_types(&db, "people")
        .iter()
        .all(|t| *t == ColType::Text));
    let rows = db.scan("people").unwrap();
    assert_eq!(rows[0].values[0], Value::Text("1".into()));
    assert_eq!(rows[0].values[2], Value::Text("98.5".into()));
}

#[test]
fn broken_input_is_a_hard_error() {
    let dir = temp_dir("broken");
    let out = dir.join("broken.omoikane");
    let res = run(&[
        "pgdump",
        fixture("broken.sql").to_str().unwrap(),
        out.to_str().unwrap(),
    ]);
    assert!(!res.status.success());
    assert!(
        stderr_of(&res).contains("nothing could be imported"),
        "{}",
        stderr_of(&res)
    );
}

#[test]
fn insert_into_unknown_table_warns_but_succeeds() {
    let dir = temp_dir("orphan");
    let out = dir.join("orphan.omoikane");
    let res = run(&[
        "pgdump",
        fixture("orphan.sql").to_str().unwrap(),
        out.to_str().unwrap(),
    ]);
    assert!(
        res.status.success(),
        "mikazuchi-dumpimport failed: {}",
        stderr_of(&res)
    );
    assert!(
        stderr_of(&res).contains("unknown table"),
        "{}",
        stderr_of(&res)
    );
    let db = Db::open(&out).unwrap();
    assert_eq!(db.row_count("real_table").unwrap(), 1);
    let rows = db.scan("real_table").unwrap();
    assert_eq!(rows[0].values[1], Value::Text("ok".into()));
}

#[test]
fn existing_output_needs_force() {
    let dir = temp_dir("force");
    let out = dir.join("dup.omoikane");
    let fixture_path = fixture("orphan.sql");
    let fixture_str = fixture_path.to_str().unwrap().to_string();
    let out_str = out.to_str().unwrap().to_string();
    let args = ["pgdump", fixture_str.as_str(), out_str.as_str()];
    let first = run(&args);
    assert!(first.status.success(), "{}", stderr_of(&first));
    let second = run(&args);
    assert!(!second.status.success());
    assert!(stderr_of(&second).contains("--force"));
    let mut forced = args.to_vec();
    forced.push("--force");
    let third = run(&forced);
    assert!(third.status.success(), "{}", stderr_of(&third));
}
