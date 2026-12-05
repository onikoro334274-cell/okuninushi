//! The query layer shared by the SQL subset and the JSON query API.
//!
//! A [`Query`] is a structured single-table query: field references are
//! column names, `rowid`, or `attrs.<key>[.<key>...]` paths into the
//! row's JSON extension attributes. The SQL parser (see `sql.rs`) and
//! the JSON parser (see [`Query::from_json`]) both produce this form,
//! and [`Db::query`](crate::Db::query) executes it.
//!
//! When a `WHERE` clause contains a comparison on an indexed column,
//! the engine uses the secondary index to narrow the candidate rows
//! before filtering; otherwise it scans the table. Results are sorted
//! by `rowid` unless `order_by` is given.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::db::{RowData, Table};
use crate::error::{Error, Result};
use crate::json::JsonValue;
use crate::value::Value;

/// Comparison operators usable in a [`Condition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub fn from_str(s: &str) -> Result<CmpOp> {
        match s {
            "eq" | "=" | "==" => Ok(CmpOp::Eq),
            "ne" | "!=" | "<>" => Ok(CmpOp::Ne),
            "lt" | "<" => Ok(CmpOp::Lt),
            "le" | "<=" => Ok(CmpOp::Le),
            "gt" | ">" => Ok(CmpOp::Gt),
            "ge" | ">=" => Ok(CmpOp::Ge),
            other => Err(Error::Query(format!("unknown comparison operator: {other}"))),
        }
    }
}

/// A boolean filter over rows.
#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    And(Vec<Condition>),
    Or(Vec<Condition>),
    Not(Box<Condition>),
    Cmp {
        field: String,
        op: CmpOp,
        value: Value,
    },
    IsNull {
        field: String,
        negated: bool,
    },
    Like {
        field: String,
        pattern: String,
        negated: bool,
    },
}

impl Condition {
    pub fn cmp(field: impl Into<String>, op: CmpOp, value: Value) -> Condition {
        Condition::Cmp {
            field: field.into(),
            op,
            value,
        }
    }
    pub fn and(items: Vec<Condition>) -> Condition {
        Condition::And(items)
    }
    pub fn or(items: Vec<Condition>) -> Condition {
        Condition::Or(items)
    }
}

/// A structured single-table query.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub table: String,
    /// Fields to return; `None` means all columns (in schema order).
    pub select: Option<Vec<String>>,
    pub condition: Option<Condition>,
    /// `(field, descending)` pairs, applied in order.
    pub order_by: Vec<(String, bool)>,
    pub limit: Option<usize>,
    pub offset: usize,
}

impl Query {
    pub fn new(table: impl Into<String>) -> Query {
        Query {
            table: table.into(),
            select: None,
            condition: None,
            order_by: Vec::new(),
            limit: None,
            offset: 0,
        }
    }

    pub fn select(mut self, fields: Vec<String>) -> Query {
        self.select = Some(fields);
        self
    }

    pub fn where_(mut self, condition: Condition) -> Query {
        self.condition = Some(condition);
        self
    }

    pub fn order_by(mut self, field: impl Into<String>, descending: bool) -> Query {
        self.order_by.push((field.into(), descending));
        self
    }

    pub fn limit(mut self, n: usize) -> Query {
        self.limit = Some(n);
        self
    }

    pub fn offset(mut self, n: usize) -> Query {
        self.offset = n;
        self
    }

    /// Parse a query from its JSON form:
    ///
    /// ```json
    /// {
    ///   "table": "tickets",
    ///   "select": ["title", "attrs.priority"],
    ///   "where": {"op": "and", "args": [
    ///       {"field": "status", "cmp": "eq", "value": "open"},
    ///       {"field": "estimate", "cmp": "ge", "value": 2}
    ///   ]},
    ///   "order_by": [{"field": "created", "dir": "desc"}],
    ///   "limit": 10, "offset": 0
    /// }
    /// ```
    ///
    /// A condition is either a leaf
    /// `{"field": ..., "cmp": "eq|ne|lt|le|gt|ge|like|is_null|is_not_null", "value": ...}`
    /// or a node `{"op": "and|or", "args": [...]}` /
    /// `{"op": "not", "arg": ...}`.
    pub fn from_json(text: &str) -> Result<Query> {
        let root = JsonValue::parse(text)?;
        let obj = match &root {
            JsonValue::Object(_) => &root,
            _ => return Err(Error::Query("query JSON must be an object".into())),
        };
        let table = match obj.get("table") {
            Some(JsonValue::Str(s)) => s.clone(),
            _ => return Err(Error::Query("query JSON needs a string \"table\"".into())),
        };
        let mut q = Query::new(table);
        if let Some(sel) = obj.get("select") {
            let items = match sel {
                JsonValue::Array(items) => items,
                _ => return Err(Error::Query("\"select\" must be an array".into())),
            };
            let mut fields = Vec::new();
            for item in items {
                match item {
                    JsonValue::Str(s) => fields.push(s.clone()),
                    _ => return Err(Error::Query("\"select\" entries must be strings".into())),
                }
            }
            q.select = Some(fields);
        }
        if let Some(w) = obj.get("where") {
            q.condition = Some(condition_from_json(w)?);
        }
        if let Some(ob) = obj.get("order_by") {
            let items = match ob {
                JsonValue::Array(items) => items,
                _ => return Err(Error::Query("\"order_by\" must be an array".into())),
            };
            for item in items {
                match item {
                    JsonValue::Str(s) => {
                        if let Some(f) = s.strip_prefix('-') {
                            q.order_by.push((f.to_string(), true));
                        } else {
                            q.order_by.push((s.clone(), false));
                        }
                    }
                    JsonValue::Object(_) => {
                        let field = match item.get("field") {
                            Some(JsonValue::Str(s)) => s.clone(),
                            _ => {
                                return Err(Error::Query(
                                    "\"order_by\" entries need a string \"field\"".into(),
                                ))
                            }
                        };
                        let desc = matches!(item.get("dir"), Some(JsonValue::Str(d)) if d == "desc");
                        q.order_by.push((field, desc));
                    }
                    _ => return Err(Error::Query("\"order_by\" entries must be strings or objects".into())),
                }
            }
        }
        if let Some(l) = obj.get("limit") {
            q.limit = Some(json_usize(l, "limit")?);
        }
        if let Some(o) = obj.get("offset") {
            q.offset = json_usize(o, "offset")?;
        }
        Ok(q)
    }
}

fn json_usize(v: &JsonValue, what: &str) -> Result<usize> {
    match v {
        JsonValue::Num(n) if *n >= 0.0 && n.fract() == 0.0 => Ok(*n as usize),
        _ => Err(Error::Query(format!("\"{what}\" must be a non-negative integer"))),
    }
}

fn condition_from_json(v: &JsonValue) -> Result<Condition> {
    if let Some(op) = v.get("op").and_then(|o| match o {
        JsonValue::Str(s) => Some(s.as_str()),
        _ => None,
    }) {
        match op {
            "and" | "or" => {
                let args = match v.get("args") {
                    Some(JsonValue::Array(items)) => items,
                    _ => return Err(Error::Query("\"args\" must be an array".into())),
                };
                let mut conds = Vec::new();
                for a in args {
                    conds.push(condition_from_json(a)?);
                }
                return Ok(if op == "and" {
                    Condition::And(conds)
                } else {
                    Condition::Or(conds)
                });
            }
            "not" => {
                let arg = v
                    .get("arg")
                    .ok_or_else(|| Error::Query("\"not\" needs an \"arg\"".into()))?;
                return Ok(Condition::Not(Box::new(condition_from_json(arg)?)));
            }
            other => return Err(Error::Query(format!("unknown condition op: {other}"))),
        }
    }
    let field = match v.get("field") {
        Some(JsonValue::Str(s)) => s.clone(),
        _ => return Err(Error::Query("condition leaf needs a string \"field\"".into())),
    };
    let cmp = match v.get("cmp") {
        Some(JsonValue::Str(s)) => s.clone(),
        _ => return Err(Error::Query("condition leaf needs a string \"cmp\"".into())),
    };
    match cmp.as_str() {
        "is_null" => Ok(Condition::IsNull {
            field,
            negated: false,
        }),
        "is_not_null" => Ok(Condition::IsNull {
            field,
            negated: true,
        }),
        "like" => {
            let pat = match v.get("value") {
                Some(JsonValue::Str(s)) => s.clone(),
                _ => return Err(Error::Query("\"like\" needs a string \"value\"".into())),
            };
            Ok(Condition::Like {
                field,
                pattern: pat,
                negated: false,
            })
        }
        _ => {
            let op = CmpOp::from_str(&cmp)?;
            let value = v
                .get("value")
                .ok_or_else(|| Error::Query("condition leaf needs a \"value\"".into()))?
                .to_value();
            Ok(Condition::Cmp { field, op, value })
        }
    }
}

/// One row of a query result. `rowid` is set for single-table queries
/// and `None` for joins.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryRow {
    pub rowid: Option<u64>,
    pub values: Vec<Value>,
}

/// The result of a SELECT: column names plus rows.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryRows {
    pub columns: Vec<String>,
    pub rows: Vec<QueryRow>,
}

/// What a statement (SQL or programmatic) produced.
#[derive(Clone, Debug, PartialEq)]
pub enum StatementResult {
    Rows(QueryRows),
    /// Rowids assigned by an INSERT.
    Inserted(Vec<u64>),
    /// Number of rows changed by an UPDATE or DELETE.
    Affected(usize),
}

// ---- field references ----

/// A resolved field reference against a table schema.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FieldRef {
    Rowid,
    Col(usize),
    /// Path into the attrs JSON document; empty path = the whole attrs.
    Attrs(Vec<String>),
}

/// Resolve a field name against a table. Accepts a column name,
/// `rowid`, `attrs`, `attrs.<key>...`, and (when `table_name` matches)
/// `<table>.<column>`.
pub(crate) fn resolve_field(
    table_name: &str,
    t: &Table,
    name: &str,
) -> Result<FieldRef> {
    if name == "rowid" {
        return Ok(FieldRef::Rowid);
    }
    if name == "attrs" {
        return Ok(FieldRef::Attrs(Vec::new()));
    }
    if let Some(rest) = name.strip_prefix("attrs.") {
        return Ok(FieldRef::Attrs(
            rest.split('.').map(|s| s.to_string()).collect(),
        ));
    }
    if let Some(rest) = name.strip_prefix(&format!("{table_name}.")) {
        if rest == "rowid" {
            return Ok(FieldRef::Rowid);
        }
        if let Some(col) = t.columns.iter().position(|c| c.name == rest) {
            return Ok(FieldRef::Col(col));
        }
        return Err(Error::Query(format!(
            "unknown field: {name} (table {table_name})"
        )));
    }
    if let Some(col) = t.columns.iter().position(|c| c.name == name) {
        return Ok(FieldRef::Col(col));
    }
    Err(Error::Query(format!(
        "unknown field: {name} (table {table_name})"
    )))
}

/// Extract a field's value from a stored row.
pub(crate) fn field_value(rowid: u64, data: &RowData, f: &FieldRef) -> Value {
    match f {
        FieldRef::Rowid => Value::Int(rowid as i64),
        FieldRef::Col(idx) => data.values[*idx].clone(),
        FieldRef::Attrs(path) => {
            if path.is_empty() {
                return Value::Json(data.attrs.clone());
            }
            match JsonValue::parse(&data.attrs) {
                Ok(doc) => doc
                    .get_path(path)
                    .map(|v| v.to_value())
                    .unwrap_or(Value::Null),
                Err(_) => Value::Null,
            }
        }
    }
}

// ---- comparison ----

/// Three-way comparison where the types are comparable; `None` when
/// they are not (e.g. Text vs Bool). Numbers compare across Int/Float,
/// and Timestamp compares with Int as epoch micros.
pub(crate) fn cmp_value(a: &Value, b: &Value) -> Option<Ordering> {
    use Value::*;
    match (a, b) {
        (Int(x), Int(y)) => Some(x.cmp(y)),
        (Timestamp(x), Timestamp(y)) => Some(x.cmp(y)),
        (Int(x), Timestamp(y)) | (Timestamp(x), Int(y)) => Some(x.cmp(y)),
        (Float(x), Float(y)) => Some(x.total_cmp(y)),
        (Int(x), Float(y)) => Some((*x as f64).total_cmp(y)),
        (Float(x), Int(y)) => Some(x.total_cmp(&(*y as f64))),
        (Text(x), Text(y)) => Some(x.cmp(y)),
        (Bool(x), Bool(y)) => Some(x.cmp(y)),
        (Json(x), Json(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// Equality used by `=` / `!=`: comparable types compare by value,
/// anything else falls back to structural equality.
pub(crate) fn values_equal(a: &Value, b: &Value) -> bool {
    match cmp_value(a, b) {
        Some(ord) => ord == Ordering::Equal,
        None => a == b,
    }
}

/// Total order for ORDER BY: Null sorts first, then comparable values,
/// then a type-rank fallback so sorting never panics.
pub(crate) fn order_cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        _ => cmp_value(a, b).unwrap_or_else(|| {
            a.type_name()
                .cmp(b.type_name())
                .then_with(|| format!("{a:?}").cmp(&format!("{b:?}")))
        }),
    }
}

/// SQL `LIKE` matching: `%` matches any run, `_` any single character.
pub(crate) fn like_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // Classic greedy match with one level of backtracking on '%'.
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star_p = pi;
            star_t = ti;
            pi += 1;
        } else if star_p != usize::MAX {
            pi = star_p + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

// ---- compiled conditions ----

#[derive(Clone, Debug)]
pub(crate) enum CompiledCondition {
    And(Vec<CompiledCondition>),
    Or(Vec<CompiledCondition>),
    Not(Box<CompiledCondition>),
    Cmp {
        field: FieldRef,
        op: CmpOp,
        value: Value,
    },
    IsNull {
        field: FieldRef,
        negated: bool,
    },
    Like {
        field: FieldRef,
        pattern: String,
        negated: bool,
    },
}

pub(crate) fn compile_condition(
    table_name: &str,
    t: &Table,
    cond: &Condition,
) -> Result<CompiledCondition> {
    Ok(match cond {
        Condition::And(items) => CompiledCondition::And(
            items
                .iter()
                .map(|c| compile_condition(table_name, t, c))
                .collect::<Result<Vec<_>>>()?,
        ),
        Condition::Or(items) => CompiledCondition::Or(
            items
                .iter()
                .map(|c| compile_condition(table_name, t, c))
                .collect::<Result<Vec<_>>>()?,
        ),
        Condition::Not(inner) => {
            CompiledCondition::Not(Box::new(compile_condition(table_name, t, inner)?))
        }
        Condition::Cmp { field, op, value } => CompiledCondition::Cmp {
            field: resolve_field(table_name, t, field)?,
            op: *op,
            value: value.clone(),
        },
        Condition::IsNull { field, negated } => CompiledCondition::IsNull {
            field: resolve_field(table_name, t, field)?,
            negated: *negated,
        },
        Condition::Like {
            field,
            pattern,
            negated,
        } => CompiledCondition::Like {
            field: resolve_field(table_name, t, field)?,
            pattern: pattern.clone(),
            negated: *negated,
        },
    })
}

pub(crate) fn eval_compiled(rowid: u64, data: &RowData, cc: &CompiledCondition) -> bool {
    match cc {
        CompiledCondition::And(items) => {
            items.iter().all(|c| eval_compiled(rowid, data, c))
        }
        CompiledCondition::Or(items) => {
            items.iter().any(|c| eval_compiled(rowid, data, c))
        }
        CompiledCondition::Not(inner) => !eval_compiled(rowid, data, inner),
        CompiledCondition::Cmp { field, op, value } => {
            let v = field_value(rowid, data, field);
            if v == Value::Null || *value == Value::Null {
                return false; // SQL semantics: comparisons with NULL are not true
            }
            match op {
                CmpOp::Eq => values_equal(&v, value),
                CmpOp::Ne => !values_equal(&v, value),
                CmpOp::Lt => cmp_value(&v, value) == Some(Ordering::Less),
                CmpOp::Le => matches!(
                    cmp_value(&v, value),
                    Some(Ordering::Less | Ordering::Equal)
                ),
                CmpOp::Gt => cmp_value(&v, value) == Some(Ordering::Greater),
                CmpOp::Ge => matches!(
                    cmp_value(&v, value),
                    Some(Ordering::Greater | Ordering::Equal)
                ),
            }
        }
        CompiledCondition::IsNull { field, negated } => {
            let is_null = field_value(rowid, data, field) == Value::Null;
            is_null != *negated
        }
        CompiledCondition::Like {
            field,
            pattern,
            negated,
        } => {
            let matched = match field_value(rowid, data, field) {
                Value::Text(s) => like_match(pattern, &s),
                _ => false,
            };
            matched != *negated
        }
    }
}

// ---- execution ----

/// Execute a single-table query against the table map.
pub(crate) fn run_query(
    tables: &BTreeMap<String, Table>,
    q: &Query,
) -> Result<QueryRows> {
    let t = tables
        .get(&q.table)
        .ok_or_else(|| Error::TableNotFound(q.table.clone()))?;

    // Resolve the select list up front so unknown fields error even on
    // an empty table.
    let (columns, select_refs): (Vec<String>, Vec<FieldRef>) = match &q.select {
        None => (
            t.columns.iter().map(|c| c.name.clone()).collect(),
            (0..t.columns.len()).map(FieldRef::Col).collect(),
        ),
        Some(fields) => {
            let mut cols = Vec::new();
            let mut refs = Vec::new();
            for f in fields {
                refs.push(resolve_field(&q.table, t, f)?);
                cols.push(f.clone());
            }
            (cols, refs)
        }
    };
    let order_refs: Vec<(FieldRef, bool)> = q
        .order_by
        .iter()
        .map(|(f, desc)| Ok((resolve_field(&q.table, t, f)?, *desc)))
        .collect::<Result<Vec<_>>>()?;
    let compiled = match &q.condition {
        Some(c) => Some(compile_condition(&q.table, t, c)?),
        None => None,
    };

    // Candidate rows: narrow with a secondary index when possible.
    let candidates: Vec<u64> = match &compiled {
        Some(cc) => match t.index_candidates(cc) {
            Some(set) => set.into_iter().collect(),
            None => t.rows.keys().copied().collect(),
        },
        None => t.rows.keys().copied().collect(),
    };

    let mut matched: Vec<(u64, &RowData)> = Vec::new();
    for rowid in candidates {
        let data = match t.rows.get(&rowid) {
            Some(d) => d,
            None => continue,
        };
        let ok = match &compiled {
            Some(cc) => eval_compiled(rowid, data, cc),
            None => true,
        };
        if ok {
            matched.push((rowid, data));
        }
    }

    if !order_refs.is_empty() {
        matched.sort_by(|(ra, da), (rb, db)| {
            for (f, desc) in &order_refs {
                let ord = order_cmp(&field_value(*ra, da, f), &field_value(*rb, db, f));
                let ord = if *desc { ord.reverse() } else { ord };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            ra.cmp(rb)
        });
    }

    let rows = matched
        .into_iter()
        .skip(q.offset)
        .take(q.limit.unwrap_or(usize::MAX))
        .map(|(rowid, data)| QueryRow {
            rowid: Some(rowid),
            values: select_refs
                .iter()
                .map(|f| field_value(rowid, data, f))
                .collect(),
        })
        .collect();
    Ok(QueryRows { columns, rows })
}
