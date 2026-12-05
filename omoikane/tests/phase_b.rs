//! Query-layer integration tests: SQL subset, JSON query API, secondary
//! indexes, foreign keys, and partial updates.

use std::fs;
use std::path::PathBuf;

use omoikane::{
    CmpOp, ColType, Column, Condition, Db, Error, Patch, Query, StatementResult, Value,
};

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> TestDir {
        let dir = std::env::temp_dir().join(format!("omoikane-it-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }
    fn db_path(&self) -> PathBuf {
        self.0.join("test.omoikane")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tickets_db(dir: &TestDir) -> Db {
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table(
        "tickets",
        vec![
            Column::new("title", ColType::Text),
            Column::new("status", ColType::Text),
            Column::new("estimate", ColType::Int),
            Column::new("created", ColType::Timestamp),
        ],
    )
    .unwrap();
    db
}

fn rows_of(result: StatementResult) -> Vec<Vec<Value>> {
    match result {
        StatementResult::Rows(r) => r.rows.into_iter().map(|row| row.values).collect(),
        other => panic!("expected Rows, got {other:?}"),
    }
}

#[test]
fn sql_select_where_order_limit() {
    let dir = TestDir::new("sql-select");
    let db = tickets_db(&dir);
    let inserted = db
        .execute_sql(
            "INSERT INTO tickets (title, status, estimate) VALUES \
             ('直す', 'open', 3), ('書く', 'closed', 1), ('調べる', 'open', 5), ('捨てる', 'open', 2)",
        )
        .unwrap();
    assert_eq!(inserted, StatementResult::Inserted(vec![1, 2, 3, 4]));

    // WHERE with AND + comparison, ORDER BY DESC.
    let got = rows_of(
        db.execute_sql(
            "SELECT title, estimate FROM tickets \
             WHERE status = 'open' AND estimate >= 3 ORDER BY estimate DESC",
        )
        .unwrap(),
    );
    assert_eq!(
        got,
        vec![
            vec![Value::Text("調べる".into()), Value::Int(5)],
            vec![Value::Text("直す".into()), Value::Int(3)],
        ]
    );

    // OR + parentheses + LIMIT/OFFSET.
    let got = rows_of(
        db.execute_sql(
            "SELECT title FROM tickets \
             WHERE (status = 'closed' OR estimate < 3) ORDER BY rowid LIMIT 1 OFFSET 1",
        )
        .unwrap(),
    );
    assert_eq!(got, vec![vec![Value::Text("捨てる".into())]]);

    // IS NULL (created was never set) and LIKE.
    let got = rows_of(
        db.execute_sql("SELECT title FROM tickets WHERE created IS NULL AND title LIKE '直%'")
            .unwrap(),
    );
    assert_eq!(got, vec![vec![Value::Text("直す".into())]]);

    // NOT + IS NOT NULL: set one timestamp through the API first.
    db.update_partial(
        "tickets",
        1,
        &Patch::new().set("created", Value::Timestamp(42)),
    )
    .unwrap();
    let got = rows_of(
        db.execute_sql("SELECT rowid FROM tickets WHERE NOT created IS NULL")
            .unwrap(),
    );
    assert_eq!(got, vec![vec![Value::Int(1)]]);
}

#[test]
fn sql_insert_update_delete() {
    let dir = TestDir::new("sql-dml");
    let db = tickets_db(&dir);
    // INSERT without a column list (schema order), attrs via pseudo-column.
    db.execute_sql(
        "INSERT INTO tickets VALUES ('a', 'open', 1, NULL), ('b', 'open', 2, NULL)",
    )
    .unwrap();
    let got = db
        .execute_sql("INSERT INTO tickets (title, status, estimate, attrs) VALUES ('c', 'open', 9, '{\"priority\":\"high\"}')")
        .unwrap();
    assert_eq!(got, StatementResult::Inserted(vec![3]));

    // attrs.<key> is addressable in WHERE.
    let got = rows_of(
        db.execute_sql("SELECT title FROM tickets WHERE attrs.priority = 'high'")
            .unwrap(),
    );
    assert_eq!(got, vec![vec![Value::Text("c".into())]]);

    // UPDATE with WHERE.
    let got = db
        .execute_sql("UPDATE tickets SET status = 'done' WHERE status = 'open' AND estimate < 5")
        .unwrap();
    assert_eq!(got, StatementResult::Affected(2));
    assert_eq!(
        db.get("tickets", 3).unwrap().unwrap().values[1],
        Value::Text("open".into())
    );

    // UPDATE of a single attrs key merges into the attrs document.
    db.execute_sql("UPDATE tickets SET attrs.priority = 'low' WHERE title = 'c'")
        .unwrap();
    let row = db.get("tickets", 3).unwrap().unwrap();
    assert_eq!(row.attrs, "{\"priority\":\"low\"}");

    // DELETE with WHERE.
    let got = db
        .execute_sql("DELETE FROM tickets WHERE status = 'done'")
        .unwrap();
    assert_eq!(got, StatementResult::Affected(2));
    assert_eq!(db.row_count("tickets").unwrap(), 1);

    // Parse and semantic errors are reported, not panics.
    assert!(matches!(
        db.execute_sql("SELECT FROM tickets"),
        Err(Error::Parse(_))
    ));
    assert!(matches!(
        db.execute_sql("SELECT nope FROM tickets"),
        Err(Error::Query(_))
    ));
    assert!(matches!(
        db.execute_sql("SELECT title FROM missing"),
        Err(Error::TableNotFound(_))
    ));
}

#[test]
fn sql_join() {
    let dir = TestDir::new("sql-join");
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table(
        "authors",
        vec![
            Column::new("name", ColType::Text),
            Column::new("country", ColType::Text),
        ],
    )
    .unwrap();
    db.create_table(
        "books",
        vec![
            Column::new("title", ColType::Text),
            Column::new("author_name", ColType::Text),
        ],
    )
    .unwrap();
    db.execute_sql("INSERT INTO authors VALUES ('ひかり', 'JP'), ('ころ', 'JP'), ('nobody', 'US')")
        .unwrap();
    db.execute_sql(
        "INSERT INTO books VALUES ('DB自作入門', 'ひかり'), ('Git運用メモ', 'ひかり'), ('旅日記', 'ころ')",
    )
    .unwrap();

    let result = db
        .execute_sql(
            "SELECT books.title, authors.country FROM books \
             JOIN authors ON books.author_name = authors.name \
             WHERE authors.name = 'ひかり' ORDER BY books.title",
        )
        .unwrap();
    match result {
        StatementResult::Rows(r) => {
            assert_eq!(
                r.columns,
                vec!["books.title".to_string(), "authors.country".to_string()]
            );
            let titles: Vec<Value> = r.rows.iter().map(|row| row.values[0].clone()).collect();
            assert_eq!(
                titles,
                vec![
                    Value::Text("DB自作入門".into()),
                    Value::Text("Git運用メモ".into())
                ]
            );
            assert!(r.rows.iter().all(|row| row.rowid.is_none()));
        }
        other => panic!("expected Rows, got {other:?}"),
    }
}

#[test]
fn json_query_api() {
    let dir = TestDir::new("json-query");
    let db = tickets_db(&dir);
    db.insert(
        "tickets",
        vec![
            Value::Text("a".into()),
            Value::Text("open".into()),
            Value::Int(3),
            Value::Null,
        ],
        "{\"priority\":\"high\"}",
    )
    .unwrap();
    db.insert(
        "tickets",
        vec![
            Value::Text("b".into()),
            Value::Text("open".into()),
            Value::Int(1),
            Value::Null,
        ],
        "{\"priority\":\"low\"}",
    )
    .unwrap();
    db.insert(
        "tickets",
        vec![
            Value::Text("c".into()),
            Value::Text("closed".into()),
            Value::Int(8),
            Value::Null,
        ],
        "{\"priority\":\"high\"}",
    )
    .unwrap();

    // Programmatic builder form.
    let q = Query::new("tickets")
        .select(vec!["title".into()])
        .where_(Condition::and(vec![
            Condition::cmp("status", CmpOp::Eq, Value::Text("open".into())),
            Condition::cmp("attrs.priority", CmpOp::Eq, Value::Text("high".into())),
        ]))
        .order_by("estimate", true);
    let via_builder = db.query(&q).unwrap();

    // The same query as JSON text.
    let via_json = db
        .query_json(
            r#"{
              "table": "tickets",
              "select": ["title"],
              "where": {"op": "and", "args": [
                {"field": "status", "cmp": "eq", "value": "open"},
                {"field": "attrs.priority", "cmp": "eq", "value": "high"}
              ]},
              "order_by": [{"field": "estimate", "dir": "desc"}]
            }"#,
        )
        .unwrap();
    assert_eq!(via_builder, via_json);
    assert_eq!(via_builder.rows.len(), 1);
    assert_eq!(via_builder.rows[0].values, vec![Value::Text("a".into())]);
    assert_eq!(via_builder.rows[0].rowid, Some(1));

    // Malformed JSON query is an error.
    assert!(db.query_json("{\"table\": 3}").is_err());
    assert!(db.query_json("not json").is_err());
}

#[test]
fn secondary_index_lifecycle() {
    let dir = TestDir::new("index");
    let path = dir.db_path();
    let prices = [10i64, 20, 30, 40, 50];
    {
        let db = Db::open(&path).unwrap();
        db.create_table(
            "items",
            vec![
                Column::new("sku", ColType::Text),
                Column::new("price", ColType::Int),
            ],
        )
        .unwrap();
        for (i, p) in prices.iter().enumerate() {
            db.insert(
                "items",
                vec![Value::Text(format!("sku-{i}")), Value::Int(*p)],
                "{}",
            )
            .unwrap();
        }
        db.create_index("items", "price").unwrap();
        db.create_index("items", "sku").unwrap();
        // Creating again is a no-op; Json/unknown columns are rejected.
        db.create_index("items", "price").unwrap();
        assert!(matches!(
            db.create_index("items", "nope"),
            Err(Error::Query(_))
        ));
        assert_eq!(
            db.indexes("items").unwrap(),
            vec!["price".to_string(), "sku".to_string()]
        );

        let q = Query::new("items").where_(Condition::cmp("price", CmpOp::Ge, Value::Int(30)));
        let got: Vec<u64> = db
            .query(&q)
            .unwrap()
            .rows
            .iter()
            .map(|r| r.rowid.unwrap())
            .collect();
        assert_eq!(got, vec![3, 4, 5]);

        // The index stays in sync across update and delete.
        db.update_partial("items", 5, &Patch::new().set("price", Value::Int(5)))
            .unwrap();
        db.delete("items", 4).unwrap();
        let got: Vec<u64> = db
            .query(&q)
            .unwrap()
            .rows
            .iter()
            .map(|r| r.rowid.unwrap())
            .collect();
        assert_eq!(got, vec![3]);

        // Equality lookup through the text index.
        let q = Query::new("items").where_(Condition::cmp(
            "sku",
            CmpOp::Eq,
            Value::Text("sku-0".into()),
        ));
        assert_eq!(db.query(&q).unwrap().rows[0].rowid, Some(1));
    }
    // Index definitions survive a reopen and keep answering correctly.
    let db = Db::open(&path).unwrap();
    assert_eq!(
        db.indexes("items").unwrap(),
        vec!["price".to_string(), "sku".to_string()]
    );
    let q = Query::new("items").where_(Condition::cmp("price", CmpOp::Lt, Value::Int(25)));
    let got: Vec<u64> = db
        .query(&q)
        .unwrap()
        .rows
        .iter()
        .map(|r| r.rowid.unwrap())
        .collect();
    assert_eq!(got, vec![1, 2, 5]);

    // Drop works and persists.
    assert!(db.drop_index("items", "sku").unwrap());
    assert!(!db.drop_index("items", "sku").unwrap());
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.indexes("items").unwrap(), vec!["price".to_string()]);
}

#[test]
fn foreign_key_checks() {
    let dir = TestDir::new("fk");
    let path = dir.db_path();
    let db = Db::open(&path).unwrap();
    db.create_table("users", vec![Column::new("name", ColType::Text)])
        .unwrap();
    db.create_table(
        "tickets",
        vec![
            Column::new("title", ColType::Text),
            Column::new("assignee", ColType::Int),
        ],
    )
    .unwrap();
    db.insert("users", vec![Value::Text("ひかり".into())], "{}")
        .unwrap(); // rowid 1
    db.insert("users", vec![Value::Text("ころ".into())], "{}")
        .unwrap(); // rowid 2
    db.add_foreign_key("tickets", "assignee", "users", "rowid")
        .unwrap();
    assert_eq!(db.foreign_keys("tickets").unwrap().len(), 1);

    // A dangling reference is rejected; NULL and valid references pass.
    assert!(matches!(
        db.insert(
            "tickets",
            vec![Value::Text("x".into()), Value::Int(99)],
            "{}"
        ),
        Err(Error::ForeignKeyViolation(_))
    ));
    db.insert(
        "tickets",
        vec![Value::Text("ok".into()), Value::Int(1)],
        "{}",
    )
    .unwrap();
    db.insert(
        "tickets",
        vec![Value::Text("unassigned".into()), Value::Null],
        "{}",
    )
    .unwrap();

    // Updates are checked too (both the patch and full-row paths).
    assert!(matches!(
        db.update_partial("tickets", 1, &Patch::new().set("assignee", Value::Int(42))),
        Err(Error::ForeignKeyViolation(_))
    ));
    assert!(matches!(
        db.update(
            "tickets",
            1,
            vec![Value::Text("ok".into()), Value::Int(42)],
            "{}"
        ),
        Err(Error::ForeignKeyViolation(_))
    ));

    // A referenced parent cannot be deleted; an unreferenced one can.
    assert!(matches!(
        db.delete("users", 1),
        Err(Error::ForeignKeyViolation(_))
    ));
    assert!(db.delete("users", 2).unwrap());

    // FK on a regular column (not rowid).
    db.create_table("teams", vec![Column::new("code", ColType::Text)])
        .unwrap();
    db.create_table(
        "members",
        vec![Column::new("team_code", ColType::Text)],
    )
    .unwrap();
    db.insert("teams", vec![Value::Text("dev".into())], "{}")
        .unwrap();
    db.add_foreign_key("members", "team_code", "teams", "code")
        .unwrap();
    assert!(matches!(
        db.insert("members", vec![Value::Text("ops".into())], "{}"),
        Err(Error::ForeignKeyViolation(_))
    ));
    db.insert("members", vec![Value::Text("dev".into())], "{}")
        .unwrap();

    // Declaring an FK over already-violating rows fails up front.
    db.create_table(
        "loose",
        vec![Column::new("owner", ColType::Int)],
    )
    .unwrap();
    db.insert("loose", vec![Value::Int(77)], "{}").unwrap();
    assert!(matches!(
        db.add_foreign_key("loose", "owner", "users", "rowid"),
        Err(Error::ForeignKeyViolation(_))
    ));
    assert!(db.foreign_keys("loose").unwrap().is_empty());

    // Declarations survive a reopen and stay enforced.
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.foreign_keys("tickets").unwrap().len(), 1);
    assert!(matches!(
        db.insert(
            "tickets",
            vec![Value::Text("y".into()), Value::Int(99)],
            "{}"
        ),
        Err(Error::ForeignKeyViolation(_))
    ));
}

#[test]
fn partial_update_semantics() {
    let dir = TestDir::new("patch");
    let path = dir.db_path();
    let db = Db::open(&path).unwrap();
    db.create_table(
        "t",
        vec![
            Column::new("title", ColType::Text),
            Column::new("status", ColType::Text),
            Column::new("estimate", ColType::Int),
        ],
    )
    .unwrap();
    db.insert(
        "t",
        vec![
            Value::Text("a".into()),
            Value::Text("open".into()),
            Value::Int(3),
        ],
        "{\"a\":1,\"b\":2}",
    )
    .unwrap();

    // Only the listed column changes.
    assert!(db
        .update_partial("t", 1, &Patch::new().set("status", Value::Text("done".into())))
        .unwrap());
    let row = db.get("t", 1).unwrap().unwrap();
    assert_eq!(
        row.values,
        vec![
            Value::Text("a".into()),
            Value::Text("done".into()),
            Value::Int(3)
        ]
    );
    assert_eq!(row.attrs, "{\"a\":1,\"b\":2}");

    // Merge: overwrite b, remove it via null would conflict — do both
    // steps explicitly: first set b and add c, then remove b.
    assert!(db
        .update_partial("t", 1, &Patch::new().merge_attrs("{\"b\":20,\"c\":\"x\"}"))
        .unwrap());
    assert_eq!(
        db.get("t", 1).unwrap().unwrap().attrs,
        "{\"a\":1,\"b\":20,\"c\":\"x\"}"
    );
    assert!(db
        .update_partial("t", 1, &Patch::new().merge_attrs("{\"b\":null}"))
        .unwrap());
    assert_eq!(db.get("t", 1).unwrap().unwrap().attrs, "{\"a\":1,\"c\":\"x\"}");

    // Whole-attrs replacement.
    assert!(db
        .update_partial("t", 1, &Patch::new().attrs("{\"z\":0}"))
        .unwrap());
    assert_eq!(db.get("t", 1).unwrap().unwrap().attrs, "{\"z\":0}");

    // Errors: wrong type, unknown column, conflicting attrs modes.
    assert!(matches!(
        db.update_partial("t", 1, &Patch::new().set("estimate", Value::Text("x".into()))),
        Err(Error::TypeMismatch { .. })
    ));
    assert!(matches!(
        db.update_partial("t", 1, &Patch::new().set("nope", Value::Int(1))),
        Err(Error::Query(_))
    ));
    let mut both = Patch::new();
    both.attrs = Some("{}".into());
    both.merge_attrs = Some("{}".into());
    assert!(matches!(
        db.update_partial("t", 1, &both),
        Err(Error::Query(_))
    ));

    // Missing row: false, nothing written.
    assert!(!db
        .update_partial("t", 999, &Patch::new().set("status", Value::Text("x".into())))
        .unwrap());

    // Patches are durable.
    drop(db);
    let db = Db::open(&path).unwrap();
    let row = db.get("t", 1).unwrap().unwrap();
    assert_eq!(row.values[1], Value::Text("done".into()));
    assert_eq!(row.attrs, "{\"z\":0}");
}
