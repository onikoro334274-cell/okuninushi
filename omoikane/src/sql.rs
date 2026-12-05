//! A hand-written parser for the Omoikane SQL subset.
//!
//! Supported grammar (keywords are case-insensitive):
//!
//! ```text
//! SELECT <* | field, ...> FROM <table>
//!        [ [INNER] JOIN <table> ON <field> = <field> ]
//!        [ WHERE <expr> ] [ ORDER BY <field> [ASC|DESC], ... ]
//!        [ LIMIT <n> [OFFSET <m>] ]
//! INSERT INTO <table> [ ( <col>, ... ) ] VALUES ( <lit>, ... ) [, (...)]
//! UPDATE <table> SET <field> = <lit> [, ...] [ WHERE <expr> ]
//! DELETE FROM <table> [ WHERE <expr> ]
//! <expr>  := or of ands of [NOT] predicates, parentheses allowed
//! <pred>  := <field> (=|!=|<>|<|<=|>|>=) <lit>
//!          | <field> IS [NOT] NULL
//!          | <field> [NOT] LIKE '<pattern>'
//! <field> := <col> | rowid | attrs[.<key>...] | <table>.<col>
//! <lit>   := integer | float | '<string>' | TRUE | FALSE | NULL
//! ```
//!
//! Field references are kept as dotted strings (`t.title`,
//! `attrs.priority`) and resolved by the query layer at execution
//! time. In INSERT, a pseudo-column named `attrs` takes a string
//! literal holding the row's JSON extension attributes.

use crate::error::{Error, Result};
use crate::query::{CmpOp, Condition};
use crate::value::Value;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Statement {
    Select(SelectStmt),
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SelectStmt {
    /// Raw select items: `"*"` / `"t.*"` expand at execution time.
    pub select: Vec<String>,
    pub from: String,
    pub join: Option<JoinStmt>,
    pub condition: Option<Condition>,
    pub order_by: Vec<(String, bool)>,
    pub limit: Option<usize>,
    pub offset: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JoinStmt {
    pub table: String,
    pub left_field: String,
    pub right_field: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InsertStmt {
    pub table: String,
    /// Column names as written; `None` = all columns in schema order.
    /// May include the pseudo-column `attrs`.
    pub columns: Option<Vec<String>>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UpdateStmt {
    pub table: String,
    /// `(field, literal)` assignments; field may be a column, `attrs`,
    /// or `attrs.<key>` (a merge of that single key).
    pub assignments: Vec<(String, Value)>,
    pub condition: Option<Condition>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DeleteStmt {
    pub table: String,
    pub condition: Option<Condition>,
}

pub(crate) fn parse_statement(sql: &str) -> Result<Statement> {
    let toks = lex(sql)?;
    let mut p = Parser { toks, pos: 0 };
    let stmt = p.statement()?;
    if p.peek() == &Tok::Semi {
        p.pos += 1;
    }
    if p.peek() != &Tok::Eof {
        return Err(Error::Parse(format!(
            "unexpected trailing input: {:?}",
            p.peek()
        )));
    }
    Ok(stmt)
}

// ---- lexer ----

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Num(String),
    Str(String),
    Op(String),
    LParen,
    RParen,
    Comma,
    Star,
    Dot,
    Semi,
    Eof,
}

fn lex(sql: &str) -> Result<Vec<Tok>> {
    let chars: Vec<char> = sql.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if c.is_whitespace() => i += 1,
            '(' => {
                toks.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                toks.push(Tok::RParen);
                i += 1;
            }
            ',' => {
                toks.push(Tok::Comma);
                i += 1;
            }
            '*' => {
                toks.push(Tok::Star);
                i += 1;
            }
            '.' => {
                toks.push(Tok::Dot);
                i += 1;
            }
            ';' => {
                toks.push(Tok::Semi);
                i += 1;
            }
            '=' => {
                toks.push(Tok::Op("=".into()));
                i += 1;
            }
            '<' => {
                if chars.get(i + 1) == Some(&'=') {
                    toks.push(Tok::Op("<=".into()));
                    i += 2;
                } else if chars.get(i + 1) == Some(&'>') {
                    toks.push(Tok::Op("<>".into()));
                    i += 2;
                } else {
                    toks.push(Tok::Op("<".into()));
                    i += 1;
                }
            }
            '>' => {
                if chars.get(i + 1) == Some(&'=') {
                    toks.push(Tok::Op(">=".into()));
                    i += 2;
                } else {
                    toks.push(Tok::Op(">".into()));
                    i += 1;
                }
            }
            '!' => {
                if chars.get(i + 1) == Some(&'=') {
                    toks.push(Tok::Op("!=".into()));
                    i += 2;
                } else {
                    return Err(Error::Parse("unexpected '!' (did you mean !=?)".into()));
                }
            }
            '-' => {
                toks.push(Tok::Op("-".into()));
                i += 1;
            }
            '\'' => {
                // String literal; '' is an escaped quote.
                let mut s = String::new();
                i += 1;
                loop {
                    match chars.get(i) {
                        None => return Err(Error::Parse("unterminated string literal".into())),
                        Some('\'') => {
                            if chars.get(i + 1) == Some(&'\'') {
                                s.push('\'');
                                i += 2;
                            } else {
                                i += 1;
                                break;
                            }
                        }
                        Some(&ch) => {
                            s.push(ch);
                            i += 1;
                        }
                    }
                }
                toks.push(Tok::Str(s));
            }
            '"' => {
                // Quoted identifier.
                let mut s = String::new();
                i += 1;
                loop {
                    match chars.get(i) {
                        None => {
                            return Err(Error::Parse("unterminated quoted identifier".into()))
                        }
                        Some('"') => {
                            i += 1;
                            break;
                        }
                        Some(&ch) => {
                            s.push(ch);
                            i += 1;
                        }
                    }
                }
                toks.push(Tok::Ident(s));
            }
            c if c.is_ascii_digit() => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_digit()
                        || chars[i] == '.'
                        || chars[i] == 'e'
                        || chars[i] == 'E'
                        || chars[i] == '+'
                        || chars[i] == '-')
                {
                    // Stop a +/- that is not part of an exponent.
                    if (chars[i] == '+' || chars[i] == '-')
                        && !matches!(chars[i - 1], 'e' | 'E')
                    {
                        break;
                    }
                    i += 1;
                }
                toks.push(Tok::Num(chars[start..i].iter().collect()));
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                toks.push(Tok::Ident(chars[start..i].iter().collect()));
            }
            other => {
                return Err(Error::Parse(format!("unexpected character: {other}")));
            }
        }
    }
    toks.push(Tok::Eof);
    Ok(toks)
}

// ---- parser ----

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos]
    }

    fn bump(&mut self) -> Tok {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn at_keyword(&self, kw: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_keyword(&mut self, kw: &str) -> bool {
        if self.at_keyword(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> Result<()> {
        if self.eat_keyword(kw) {
            Ok(())
        } else {
            Err(Error::Parse(format!(
                "expected keyword {kw}, found {:?}",
                self.peek()
            )))
        }
    }

    fn expect(&mut self, tok: &Tok) -> Result<()> {
        if self.peek() == tok {
            self.pos += 1;
            Ok(())
        } else {
            Err(Error::Parse(format!(
                "expected {tok:?}, found {:?}",
                self.peek()
            )))
        }
    }

    fn ident(&mut self) -> Result<String> {
        match self.bump() {
            Tok::Ident(s) => Ok(s),
            other => Err(Error::Parse(format!("expected identifier, found {other:?}"))),
        }
    }

    /// A dotted field reference: `name`, `t.col`, `attrs.a.b`, `t.*`.
    fn field_ref(&mut self) -> Result<String> {
        let mut name = self.ident()?;
        loop {
            if self.peek() == &Tok::Dot {
                self.pos += 1;
                if self.peek() == &Tok::Star {
                    self.pos += 1;
                    name.push_str(".*");
                    break;
                }
                name.push('.');
                name.push_str(&self.ident()?);
            } else {
                break;
            }
        }
        Ok(name)
    }

    fn literal(&mut self) -> Result<Value> {
        match self.bump() {
            Tok::Num(text) => parse_number(&text),
            Tok::Str(s) => Ok(Value::Text(s)),
            Tok::Op(op) if op == "-" => match self.bump() {
                Tok::Num(text) => {
                    let v = parse_number(&text)?;
                    match v {
                        Value::Int(i) => Ok(Value::Int(-i)),
                        Value::Float(x) => Ok(Value::Float(-x)),
                        _ => unreachable!(),
                    }
                }
                other => Err(Error::Parse(format!(
                    "expected number after '-', found {other:?}"
                ))),
            },
            Tok::Ident(word) => match word.to_ascii_uppercase().as_str() {
                "TRUE" => Ok(Value::Bool(true)),
                "FALSE" => Ok(Value::Bool(false)),
                "NULL" => Ok(Value::Null),
                _ => Err(Error::Parse(format!(
                    "expected literal, found identifier {word}"
                ))),
            },
            other => Err(Error::Parse(format!("expected literal, found {other:?}"))),
        }
    }

    fn statement(&mut self) -> Result<Statement> {
        if self.at_keyword("SELECT") {
            Ok(Statement::Select(self.select_stmt()?))
        } else if self.at_keyword("INSERT") {
            Ok(Statement::Insert(self.insert_stmt()?))
        } else if self.at_keyword("UPDATE") {
            Ok(Statement::Update(self.update_stmt()?))
        } else if self.at_keyword("DELETE") {
            Ok(Statement::Delete(self.delete_stmt()?))
        } else {
            Err(Error::Parse(format!(
                "expected SELECT, INSERT, UPDATE or DELETE, found {:?}",
                self.peek()
            )))
        }
    }

    fn select_stmt(&mut self) -> Result<SelectStmt> {
        self.expect_keyword("SELECT")?;
        let mut select = Vec::new();
        loop {
            if self.peek() == &Tok::Star {
                self.pos += 1;
                select.push("*".to_string());
            } else {
                select.push(self.field_ref()?);
            }
            if self.peek() == &Tok::Comma {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.expect_keyword("FROM")?;
        let from = self.ident()?;
        let mut join = None;
        if self.at_keyword("JOIN") || self.at_keyword("INNER") {
            self.eat_keyword("INNER");
            self.expect_keyword("JOIN")?;
            let table = self.ident()?;
            self.expect_keyword("ON")?;
            let left_field = self.field_ref()?;
            match self.bump() {
                Tok::Op(op) if op == "=" => {}
                other => {
                    return Err(Error::Parse(format!(
                        "JOIN ON needs '=', found {other:?}"
                    )))
                }
            }
            let right_field = self.field_ref()?;
            join = Some(JoinStmt {
                table,
                left_field,
                right_field,
            });
        } else if self.at_keyword("LEFT") || self.at_keyword("CROSS") {
            return Err(Error::Parse(
                "only INNER JOIN is supported in the SQL subset".into(),
            ));
        }
        let condition = if self.eat_keyword("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_keyword("ORDER") {
            self.expect_keyword("BY")?;
            loop {
                let field = self.field_ref()?;
                let desc = if self.eat_keyword("DESC") {
                    true
                } else {
                    self.eat_keyword("ASC");
                    false
                };
                order_by.push((field, desc));
                if self.peek() == &Tok::Comma {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        }
        let mut limit = None;
        let mut offset = 0;
        if self.eat_keyword("LIMIT") {
            limit = Some(self.usize_literal("LIMIT")?);
            if self.eat_keyword("OFFSET") {
                offset = self.usize_literal("OFFSET")?;
            }
        }
        Ok(SelectStmt {
            select,
            from,
            join,
            condition,
            order_by,
            limit,
            offset,
        })
    }

    fn usize_literal(&mut self, what: &str) -> Result<usize> {
        match self.bump() {
            Tok::Num(text) => text
                .parse::<usize>()
                .map_err(|_| Error::Parse(format!("{what} needs a non-negative integer"))),
            other => Err(Error::Parse(format!(
                "{what} needs a number, found {other:?}"
            ))),
        }
    }

    fn insert_stmt(&mut self) -> Result<InsertStmt> {
        self.expect_keyword("INSERT")?;
        self.expect_keyword("INTO")?;
        let table = self.ident()?;
        let columns = if self.peek() == &Tok::LParen {
            self.pos += 1;
            let mut cols = Vec::new();
            loop {
                cols.push(self.ident()?);
                if self.peek() == &Tok::Comma {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            self.expect(&Tok::RParen)?;
            Some(cols)
        } else {
            None
        };
        self.expect_keyword("VALUES")?;
        let mut rows = Vec::new();
        loop {
            self.expect(&Tok::LParen)?;
            let mut row = Vec::new();
            loop {
                row.push(self.literal()?);
                if self.peek() == &Tok::Comma {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            self.expect(&Tok::RParen)?;
            rows.push(row);
            if self.peek() == &Tok::Comma {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(InsertStmt {
            table,
            columns,
            rows,
        })
    }

    fn update_stmt(&mut self) -> Result<UpdateStmt> {
        self.expect_keyword("UPDATE")?;
        let table = self.ident()?;
        self.expect_keyword("SET")?;
        let mut assignments = Vec::new();
        loop {
            let field = self.field_ref()?;
            match self.bump() {
                Tok::Op(op) if op == "=" => {}
                other => {
                    return Err(Error::Parse(format!(
                        "expected '=' in SET, found {other:?}"
                    )))
                }
            }
            let value = self.literal()?;
            assignments.push((field, value));
            if self.peek() == &Tok::Comma {
                self.pos += 1;
            } else {
                break;
            }
        }
        let condition = if self.eat_keyword("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(UpdateStmt {
            table,
            assignments,
            condition,
        })
    }

    fn delete_stmt(&mut self) -> Result<DeleteStmt> {
        self.expect_keyword("DELETE")?;
        self.expect_keyword("FROM")?;
        let table = self.ident()?;
        let condition = if self.eat_keyword("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(DeleteStmt { table, condition })
    }

    // WHERE expressions: OR < AND < NOT < primary.
    fn expr(&mut self) -> Result<Condition> {
        let first = self.and_expr()?;
        if !self.at_keyword("OR") {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat_keyword("OR") {
            items.push(self.and_expr()?);
        }
        Ok(Condition::Or(items))
    }

    fn and_expr(&mut self) -> Result<Condition> {
        let first = self.not_expr()?;
        if !self.at_keyword("AND") {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat_keyword("AND") {
            items.push(self.not_expr()?);
        }
        Ok(Condition::And(items))
    }

    fn not_expr(&mut self) -> Result<Condition> {
        if self.eat_keyword("NOT") {
            let inner = self.not_expr()?;
            return Ok(Condition::Not(Box::new(inner)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Condition> {
        if self.peek() == &Tok::LParen {
            self.pos += 1;
            let inner = self.expr()?;
            self.expect(&Tok::RParen)?;
            return Ok(inner);
        }
        let field = self.field_ref()?;
        if self.eat_keyword("IS") {
            let negated = self.eat_keyword("NOT");
            self.expect_keyword("NULL")?;
            return Ok(Condition::IsNull { field, negated });
        }
        let negated = self.eat_keyword("NOT");
        if self.eat_keyword("LIKE") {
            let pattern = match self.bump() {
                Tok::Str(s) => s,
                other => {
                    return Err(Error::Parse(format!(
                        "LIKE needs a string pattern, found {other:?}"
                    )))
                }
            };
            return Ok(Condition::Like {
                field,
                pattern,
                negated,
            });
        }
        if negated {
            return Err(Error::Parse("NOT is only supported before LIKE".into()));
        }
        match self.bump() {
            Tok::Op(op) => {
                let cmp = CmpOp::from_str(&op)
                    .map_err(|_| Error::Parse(format!("unsupported operator: {op}")))?;
                let value = self.literal()?;
                Ok(Condition::Cmp { field, op: cmp, value })
            }
            other => Err(Error::Parse(format!(
                "expected comparison operator, found {other:?}"
            ))),
        }
    }
}

fn parse_number(text: &str) -> Result<Value> {
    if !text.contains(['.', 'e', 'E']) {
        if let Ok(i) = text.parse::<i64>() {
            return Ok(Value::Int(i));
        }
    }
    text.parse::<f64>()
        .map(Value::Float)
        .map_err(|_| Error::Parse(format!("invalid number literal: {text}")))
}
