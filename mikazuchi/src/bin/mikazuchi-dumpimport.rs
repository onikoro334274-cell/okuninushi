//! mikazuchi-dumpimport — import data from PostgreSQL / MySQL into an Omoikane file.
//!
//! Usage:
//!   mikazuchi-dumpimport pgdump    <dump.sql> <out.omoikane> [--force]
//!   mikazuchi-dumpimport mysqldump <dump.sql> <out.omoikane> [--force]
//!   mikazuchi-dumpimport csv <file.csv> <out.omoikane> --table <name>
//!             --columns <name:type,...> [--no-header]
//!             [--delimiter <char|tab>] [--force]
//!
//! Design notes:
//! - This tool is a second binary in the standalone `mikazuchi` crate
//!   (outside the main workspace, like the SQLite migration tool), and
//!   depends only on the standard library + omoikane. There is no live
//!   database connection mode on purpose: dump a database with the
//!   vendor client (`pg_dump` / `mysqldump`) and import the file.
//! - SQL dumps are read as a stream of statements; the whole file is
//!   never loaded into memory (a single statement is the unit, plus
//!   line-by-line processing for PostgreSQL COPY data).
//! - Only CREATE TABLE and INSERT are interpreted (plus COPY data in
//!   pg_dump output). Everything else (indexes, constraints added
//!   afterwards, SET, grants, ...) is skipped, with a warning for
//!   statement kinds we do not recognize at all.
//! - Source primary keys become ordinary columns; Omoikane assigns fresh
//!   rowids on import. Foreign keys are NOT remapped (unlike the
//!   SQLite-era mikazuchi tool): imported key values keep their
//!   source numbering, which stays self-consistent as long as whole
//!   tables are imported.
//! - Type mapping is defined in `map_type` and documented in the
//!   project README. Types with no Omoikane counterpart (arrays, bytea /
//!   BLOB, ...) are stored as Text in their source literal form, with
//!   a warning per column.
//! - A value that fails conversion becomes NULL (with a warning and a
//!   per-table counter) instead of aborting the import; a row whose
//!   shape is structurally wrong (wrong number of values) is skipped
//!   and counted. The summary at the end reports both.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::ExitCode;

use omoikane::{ColType, Column, Db, Value};

// ---------------------------------------------------------------------------
// Basics: dialects, raw values, reporting
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dialect {
    Pg,
    MySql,
}

/// A literal value as read from a dump, before conversion to the
/// target column type.
#[derive(Clone, Debug)]
enum RawVal {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
    /// A hexadecimal literal (`0x...` in MySQL, `X'...'` in PG).
    /// Kept as digit text so it can become either a number or the
    /// hex text form of a binary column.
    Hex(String),
}

#[derive(Default)]
struct TableStat {
    rows: u64,
    nulled: u64,
    skipped: u64,
}

#[derive(Default)]
struct Report {
    warnings: usize,
    tables: BTreeMap<String, TableStat>,
    statements_skipped: usize,
}

impl Report {
    fn warn(&mut self, msg: String) {
        self.warnings += 1;
        if self.warnings <= 50 {
            eprintln!("warning: {msg}");
        } else if self.warnings == 51 {
            eprintln!("warning: (further warnings suppressed)");
        }
    }
    fn stat(&mut self, table: &str) -> &mut TableStat {
        self.tables.entry(table.to_string()).or_default()
    }
}

// ---------------------------------------------------------------------------
// Timestamps: text -> epoch microseconds (UTC)
// ---------------------------------------------------------------------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    // Howard Hinnant's days-from-civil algorithm.
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parse `YYYY-MM-DD [HH:MM:SS[.ffffff]] [Z|±HH[:MM]]` (the separator
/// may be a space or `T`). Naive values are interpreted as UTC.
/// Returns epoch microseconds.
fn parse_timestamp(s: &str) -> Result<i64, String> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("infinity") || s.eq_ignore_ascii_case("-infinity") {
        return Err(format!("timestamp value '{s}' is not finite"));
    }
    // Split date and the rest at the first space or 'T'.
    let (date_part, rest) = match s.find(|c| c == ' ' || c == 'T') {
        Some(idx) => (&s[..idx], s[idx + 1..].trim()),
        None => (s, ""),
    };
    let dparts: Vec<&str> = date_part.split('-').collect();
    if dparts.len() != 3 {
        return Err(format!("bad date '{date_part}'"));
    }
    let year: i64 = dparts[0].parse().map_err(|_| format!("bad year in '{s}'"))?;
    let month: i64 = dparts[1].parse().map_err(|_| format!("bad month in '{s}'"))?;
    let day: i64 = dparts[2].parse().map_err(|_| format!("bad day in '{s}'"))?;
    if year == 0 && month == 0 && day == 0 {
        return Err("zero date (0000-00-00) has no timestamp value".to_string());
    }
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Err(format!("date out of range: '{date_part}'"));
    }
    let mut days = days_from_civil(year, month, day);
    if rest.is_empty() {
        return Ok(days * 86_400_000_000);
    }
    // The rest is a time, optionally followed by a zone designator
    // (attached like `10:00:00+09` or separate like `10:00:00 +09`).
    let (time_part, tz_part) = split_time_tz(rest);
    let tparts: Vec<&str> = time_part.split(':').collect();
    if tparts.len() < 2 || tparts.len() > 3 {
        return Err(format!("bad time '{time_part}'"));
    }
    let hour: i64 = tparts[0].parse().map_err(|_| format!("bad hour in '{s}'"))?;
    let min: i64 = tparts[1].parse().map_err(|_| format!("bad minute in '{s}'"))?;
    let (sec, frac_micros) = if tparts.len() == 3 {
        let sp = tparts[2];
        let (sec_s, frac_s) = match sp.find('.') {
            Some(idx) => (&sp[..idx], &sp[idx + 1..]),
            None => (sp, ""),
        };
        let sec: i64 = sec_s.parse().map_err(|_| format!("bad second in '{s}'"))?;
        let mut micros: i64 = 0;
        let mut scale: i64 = 100_000;
        for ch in frac_s.chars() {
            if !ch.is_ascii_digit() {
                return Err(format!("bad fractional seconds in '{s}'"));
            }
            if scale > 0 {
                micros += ch.to_digit(10).unwrap() as i64 * scale;
                scale /= 10;
            }
        }
        (sec, micros)
    } else {
        (0, 0)
    };
    let (mut hour, min, sec) = (hour, min, sec);
    if hour == 24 && min == 0 && sec == 0 && frac_micros == 0 {
        days += 1;
        hour = 0;
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return Err(format!("time out of range: '{time_part}'"));
    }
    let offset_secs = parse_tz_offset(tz_part)?;
    let local = days * 86_400 + hour * 3600 + min * 60 + sec;
    Ok((local - offset_secs) * 1_000_000 + frac_micros)
}

/// Split `10:30:00+09`, `10:30:00 +09:00`, `10:30:00Z` into the time
/// and the zone designator ("" when absent).
fn split_time_tz(rest: &str) -> (&str, &str) {
    if let Some(idx) = rest.find(' ') {
        return (rest[..idx].trim(), rest[idx + 1..].trim());
    }
    if let Some(stripped) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        return (stripped, "Z");
    }
    // Attached offset: find a '+' or '-' that starts a plausible
    // offset (after at least "HH:MM" of time).
    let bytes = rest.as_bytes();
    for i in (5..bytes.len()).rev() {
        if bytes[i] == b'+' || bytes[i] == b'-' {
            return (&rest[..i], &rest[i..]);
        }
    }
    (rest, "")
}

fn parse_tz_offset(tz: &str) -> Result<i64, String> {
    if tz.is_empty() || tz == "Z" || tz == "z" {
        return Ok(0);
    }
    let (sign, body) = match tz.as_bytes().first() {
        Some(b'+') => (1i64, &tz[1..]),
        Some(b'-') => (-1i64, &tz[1..]),
        _ => return Err(format!("bad time zone '{tz}'")),
    };
    let digits: String = body.chars().filter(|c| *c != ':').collect();
    if digits.len() < 2 || digits.len() > 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("bad time zone '{tz}'"));
    }
    let hh: i64 = digits[..2].parse().unwrap();
    let mm: i64 = if digits.len() > 2 {
        digits[2..].parse().unwrap()
    } else {
        0
    };
    Ok(sign * (hh * 3600 + mm * 60))
}

// ---------------------------------------------------------------------------
// Type mapping
// ---------------------------------------------------------------------------

/// Map a source type phrase to an Omoikane column type. Returns the type
/// and an optional warning (for lossy or text-ified mappings).
/// `phrase` is the normalized (lowercase, single-spaced) type name
/// without parentheses; `paren` is the first parenthesized argument
/// text (e.g. "10,2" or "1"); `array` marks PG `[]` suffixes.
fn map_type(
    dialect: Dialect,
    phrase: &str,
    paren: Option<&str>,
    array: bool,
) -> (ColType, Option<String>) {
    if array {
        return (
            ColType::Text,
            Some(format!(
                "array type '{phrase}[]' has no Omoikane counterpart; stored as Text (source literal form)"
            )),
        );
    }
    let float_precision = |name: &str| {
        (
            ColType::Float,
            Some(format!(
                "{name} is stored as Float (f64); exact decimal precision is not preserved"
            )),
        )
    };
    let textified = |name: &str, why: &str| {
        (
            ColType::Text,
            Some(format!("{name} {why}; stored as Text (source literal form)")),
        )
    };
    match dialect {
        Dialect::Pg => match phrase {
            "smallint" | "int2" | "integer" | "int" | "int4" | "bigint" | "int8" | "serial"
            | "bigserial" | "smallserial" => (ColType::Int, None),
            "real" | "float4" | "float8" | "double precision" | "float" => (ColType::Float, None),
            "numeric" | "decimal" => float_precision(phrase),
            "money" => textified("money", "is locale-formatted"),
            "boolean" | "bool" => (ColType::Bool, None),
            "character" | "char" | "character varying" | "varchar" | "text" | "name" | "uuid"
            | "citext" | "inet" | "cidr" | "macaddr" | "macaddr8" => (ColType::Text, None),
            "date" => (ColType::Timestamp, None),
            "timestamp" | "timestamp without time zone" | "timestamp with time zone"
            | "timestamptz" => (ColType::Timestamp, None),
            "time" | "time without time zone" | "time with time zone" | "timetz" => {
                textified(phrase, "has no date component")
            }
            "interval" => textified("interval", "has no single epoch value"),
            "json" | "jsonb" => (ColType::Json, None),
            "bytea" => textified("bytea", "is binary data"),
            "bit" | "bit varying" | "varbit" => textified(phrase, "is a bit string"),
            "xml" => textified("xml", "is stored verbatim"),
            other => (
                ColType::Text,
                Some(format!(
                    "unrecognized PostgreSQL type '{other}'; stored as Text"
                )),
            ),
        },
        Dialect::MySql => match phrase {
            "tinyint" => {
                if paren.map(str::trim) == Some("1") {
                    (ColType::Bool, None)
                } else {
                    (ColType::Int, None)
                }
            }
            "boolean" | "bool" => (ColType::Bool, None),
            "smallint" | "mediumint" | "int" | "integer" | "bigint" | "year" => {
                (ColType::Int, None)
            }
            "decimal" | "numeric" => float_precision(phrase),
            "float" | "double" | "double precision" | "real" => (ColType::Float, None),
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum"
            | "set" => (ColType::Text, None),
            "datetime" | "timestamp" => (ColType::Timestamp, None),
            "date" => (ColType::Timestamp, None),
            "time" => textified("time", "has no date component"),
            "json" => (ColType::Json, None),
            "tinyblob" | "blob" | "mediumblob" | "longblob" | "binary" | "varbinary" => {
                textified(phrase, "is binary data (hex literals are kept as hex text)")
            }
            "bit" => (
                ColType::Int,
                Some("bit is converted to Int on a best-effort basis".to_string()),
            ),
            other => (
                ColType::Text,
                Some(format!(
                    "unrecognized MySQL type '{other}'; stored as Text"
                )),
            ),
        },
    }
}

/// Type names accepted in CSV `--columns` definitions.
fn parse_type_spec(spec: &str) -> Option<ColType> {
    match spec.trim().to_ascii_lowercase().as_str() {
        "int" | "integer" | "bigint" | "smallint" => Some(ColType::Int),
        "float" | "double" | "real" | "numeric" | "decimal" => Some(ColType::Float),
        "text" | "varchar" | "char" | "string" => Some(ColType::Text),
        "bool" | "boolean" => Some(ColType::Bool),
        "timestamp" | "datetime" | "date" => Some(ColType::Timestamp),
        "json" | "jsonb" => Some(ColType::Json),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Streaming statement reader for SQL dumps
// ---------------------------------------------------------------------------

struct ByteReader<R: BufRead> {
    r: R,
}

impl<R: BufRead> ByteReader<R> {
    fn read_byte(&mut self) -> std::io::Result<Option<u8>> {
        let buf = self.r.fill_buf()?;
        if buf.is_empty() {
            return Ok(None);
        }
        let b = buf[0];
        self.r.consume(1);
        Ok(Some(b))
    }
    fn peek_byte(&mut self) -> std::io::Result<Option<u8>> {
        let buf = self.r.fill_buf()?;
        Ok(buf.first().copied())
    }
    /// Read one raw line (for COPY data). Returns the line without
    /// the trailing newline, or None at end of input.
    fn read_raw_line(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        let mut out = Vec::new();
        let mut any = false;
        loop {
            match self.read_byte()? {
                None => break,
                Some(b'\n') => {
                    any = true;
                    break;
                }
                Some(b) => {
                    any = true;
                    out.push(b);
                }
            }
        }
        if !any && out.is_empty() {
            return Ok(None);
        }
        if out.last() == Some(&b'\r') {
            out.pop();
        }
        Ok(Some(out))
    }
}

/// Splits a SQL dump into statements, one at a time. String literals,
/// quoted identifiers, dollar-quoted strings (PG), and comments are
/// understood so that `;` inside them does not split. Comments are
/// stripped; literal contents are preserved verbatim.
struct StmtReader<R: BufRead> {
    br: ByteReader<R>,
    dialect: Dialect,
}

impl<R: BufRead> StmtReader<R> {
    fn new(r: R, dialect: Dialect) -> Self {
        StmtReader {
            br: ByteReader { r },
            dialect,
        }
    }

    /// After a COPY ... FROM stdin statement, read its data lines
    /// through the terminating `\.` line.
    fn read_copy_line(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        self.br.read_raw_line()
    }

    /// Discard the rest of the current line. Must be called right
    /// after a `COPY ... FROM stdin;` statement has been read: the
    /// statement reader stops just past the `;`, so the newline that
    /// ends the header line is still pending. Without this, that
    /// newline is read back as an empty first "data line", which
    /// splits into a single empty field and produces a bogus
    /// "row has 1 values ... row skipped" warning once per COPY
    /// table (seen with real pg_dump 17 output). COPY data always
    /// starts on the following line, so discarding the remainder of
    /// the header line is the correct synchronization.
    fn finish_line(&mut self) -> std::io::Result<()> {
        loop {
            match self.br.read_byte()? {
                None | Some(b'\n') => return Ok(()),
                Some(_) => continue,
            }
        }
    }

    fn next_statement(&mut self) -> std::io::Result<Option<String>> {
        let mut out: Vec<u8> = Vec::new();
        loop {
            // Skip inter-statement whitespace and psql meta-command
            // lines (lines starting with '\' at a statement boundary,
            // e.g. `\connect`, `\restrict`).
            let b = match self.br.peek_byte()? {
                None => {
                    return if out.iter().all(|c| c.is_ascii_whitespace()) {
                        Ok(None)
                    } else {
                        Ok(Some(String::from_utf8_lossy(&out).trim().to_string()))
                    };
                }
                Some(b) => b,
            };
            if out.iter().all(|c| c.is_ascii_whitespace()) {
                if b == b'\\' {
                    // Meta-command line: skip to end of line.
                    let _ = self.br.read_raw_line()?;
                    out.clear();
                    continue;
                }
                if b.is_ascii_whitespace() {
                    self.br.read_byte()?;
                    out.push(b);
                    continue;
                }
                // Comments between statements are skipped by the main
                // scan below as well; fall through.
            }
            match b {
                b';' => {
                    self.br.read_byte()?;
                    let text = String::from_utf8_lossy(&out).trim().to_string();
                    if text.is_empty() {
                        out.clear();
                        continue;
                    }
                    return Ok(Some(text));
                }
                b'\'' => {
                    let backslash = self.string_backslash_mode(&out);
                    self.consume_quoted(&mut out, b'\'', backslash)?;
                }
                b'"' => {
                    // PG: quoted identifier. MySQL: string (or
                    // identifier under ANSI_QUOTES; either way the
                    // quoting rules we need are the same here).
                    let backslash = self.dialect == Dialect::MySql;
                    self.consume_quoted(&mut out, b'"', backslash)?;
                }
                b'`' if self.dialect == Dialect::MySql => {
                    self.consume_quoted(&mut out, b'`', false)?;
                }
                b'-' => {
                    // Possible line comment: `--` followed by
                    // whitespace / end of input.
                    self.br.read_byte()?;
                    if self.br.peek_byte()? == Some(b'-') {
                        // Look one byte further to confirm.
                        self.br.read_byte()?;
                        match self.br.peek_byte()? {
                            None => {
                                out.push(b' ');
                            }
                            Some(c) if c == b'\n' || c == b'\r' || c.is_ascii_whitespace() => {
                                self.skip_line_comment();
                                out.push(b' ');
                            }
                            Some(_) => {
                                out.push(b'-');
                                out.push(b'-');
                            }
                        }
                    } else {
                        out.push(b'-');
                    }
                }
                b'#' if self.dialect == Dialect::MySql => {
                    self.br.read_byte()?;
                    self.skip_line_comment();
                    out.push(b' ');
                }
                b'/' => {
                    self.br.read_byte()?;
                    if self.br.peek_byte()? == Some(b'*') {
                        self.br.read_byte()?;
                        self.skip_block_comment()?;
                        out.push(b' ');
                    } else {
                        out.push(b'/');
                    }
                }
                b'$' if self.dialect == Dialect::Pg => {
                    if !self.try_consume_dollar_string(&mut out)? {
                        self.br.read_byte()?;
                        out.push(b'$');
                    }
                }
                _ => {
                    self.br.read_byte()?;
                    out.push(b);
                }
            }
        }
    }

    /// Whether a string literal starting now uses backslash escapes:
    /// always in MySQL; in PG only for E'...' strings.
    fn string_backslash_mode(&self, out: &[u8]) -> bool {
        match self.dialect {
            Dialect::MySql => true,
            Dialect::Pg => {
                let n = out.len();
                if n == 0 {
                    return false;
                }
                let last = out[n - 1];
                if last != b'E' && last != b'e' {
                    return false;
                }
                n == 1 || !is_ident_byte(out[n - 2])
            }
        }
    }

    fn consume_quoted(
        &mut self,
        out: &mut Vec<u8>,
        quote: u8,
        backslash: bool,
    ) -> std::io::Result<()> {
        // Opening quote.
        self.br.read_byte()?;
        out.push(quote);
        loop {
            let b = match self.br.read_byte()? {
                None => return Ok(()), // unterminated; let caller cope
                Some(b) => b,
            };
            out.push(b);
            if backslash && b == b'\\' {
                if let Some(next) = self.br.read_byte()? {
                    out.push(next);
                }
                continue;
            }
            if b == quote {
                if self.br.peek_byte()? == Some(quote) {
                    self.br.read_byte()?;
                    out.push(quote);
                    continue;
                }
                return Ok(());
            }
        }
    }

    fn skip_line_comment(&mut self) {
        loop {
            match self.br.read_byte() {
                Ok(Some(b'\n')) | Ok(None) => return,
                Ok(Some(_)) => continue,
                Err(_) => return,
            }
        }
    }

    fn skip_block_comment(&mut self) -> std::io::Result<()> {
        let mut prev = 0u8;
        loop {
            let b = match self.br.read_byte()? {
                None => return Ok(()),
                Some(b) => b,
            };
            if prev == b'*' && b == b'/' {
                return Ok(());
            }
            prev = b;
        }
    }

    /// If a dollar-quoted string starts at the current position,
    /// consume it (including delimiters) into `out` and return true.
    fn try_consume_dollar_string(&mut self, out: &mut Vec<u8>) -> std::io::Result<bool> {
        // We need lookahead beyond one byte: read the candidate tag
        // from the buffered reader without committing if it is not a
        // dollar quote. BufRead::fill_buf gives us the lookahead.
        let tag: Vec<u8> = {
            let buf = self.br.r.fill_buf()?;
            if buf.is_empty() || buf[0] != b'$' {
                return Ok(false);
            }
            let mut i = 1;
            let mut tag = Vec::new();
            let valid = loop {
                if i >= buf.len() {
                    // Tag spans past the buffer; treat as not a
                    // dollar quote (tags are short in practice).
                    break false;
                }
                let c = buf[i];
                if c == b'$' {
                    break true;
                }
                if is_ident_byte(c) && !(i == 1 && c.is_ascii_digit()) {
                    tag.push(c);
                    i += 1;
                } else {
                    break false;
                }
            };
            if !valid {
                return Ok(false);
            }
            tag
        };
        // Consume `$tag$`.
        let open_len = tag.len() + 2;
        for _ in 0..open_len {
            let b = self.br.read_byte()?.unwrap_or(b'$');
            out.push(b);
        }
        // Consume until the same delimiter.
        let mut delim: Vec<u8> = vec![b'$'];
        delim.extend_from_slice(&tag);
        delim.push(b'$');
        let mut matched = 0usize;
        loop {
            let b = match self.br.read_byte()? {
                None => return Ok(true),
                Some(b) => b,
            };
            out.push(b);
            if b == delim[matched] {
                matched += 1;
                if matched == delim.len() {
                    return Ok(true);
                }
            } else {
                matched = if b == delim[0] { 1 } else { 0 };
            }
        }
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

// ---------------------------------------------------------------------------
// Cursor over one statement's text (for CREATE TABLE / INSERT parsing)
// ---------------------------------------------------------------------------

struct Cur<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Cur<'a> {
    fn new(s: &'a str) -> Self {
        Cur {
            b: s.as_bytes(),
            i: 0,
        }
    }
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn rest(&self) -> &'a str {
        std::str::from_utf8(&self.b[self.i..]).unwrap_or("")
    }
    fn starts_with_word(&self, w: &str) -> bool {
        let rb = self.rest().as_bytes();
        let wb = w.as_bytes();
        if rb.len() < wb.len() {
            return false;
        }
        if !rb[..wb.len()].eq_ignore_ascii_case(wb) {
            return false;
        }
        match rb.get(wb.len()) {
            None => true,
            Some(&c) => !is_ident_byte(c),
        }
    }
    fn eat_word(&mut self, w: &str) -> bool {
        self.skip_ws();
        if self.starts_with_word(w) {
            self.i += w.len();
            true
        } else {
            false
        }
    }
    fn read_word(&mut self) -> String {
        self.skip_ws();
        let start = self.i;
        while self.i < self.b.len() && is_ident_byte(self.b[self.i]) {
            self.i += 1;
        }
        String::from_utf8_lossy(&self.b[start..self.i]).into_owned()
    }
    /// Parse one identifier (quoted or bare). PG folds bare
    /// identifiers to lowercase; quoted ones keep their case.
    fn parse_ident(&mut self, dialect: Dialect) -> Option<String> {
        self.skip_ws();
        match self.peek()? {
            b'"' => {
                self.i += 1;
                let mut out = Vec::new();
                while self.i < self.b.len() {
                    let c = self.b[self.i];
                    self.i += 1;
                    if c == b'"' {
                        if self.peek() == Some(b'"') {
                            self.i += 1;
                            out.push(b'"');
                            continue;
                        }
                        return Some(String::from_utf8_lossy(&out).into_owned());
                    }
                    out.push(c);
                }
                Some(String::from_utf8_lossy(&out).into_owned())
            }
            b'`' if dialect == Dialect::MySql => {
                self.i += 1;
                let mut out = Vec::new();
                while self.i < self.b.len() {
                    let c = self.b[self.i];
                    self.i += 1;
                    if c == b'`' {
                        if self.peek() == Some(b'`') {
                            self.i += 1;
                            out.push(b'`');
                            continue;
                        }
                        return Some(String::from_utf8_lossy(&out).into_owned());
                    }
                    out.push(c);
                }
                Some(String::from_utf8_lossy(&out).into_owned())
            }
            _ => {
                let w = self.read_word();
                if w.is_empty() {
                    None
                } else if dialect == Dialect::Pg {
                    Some(w.to_lowercase())
                } else {
                    Some(w)
                }
            }
        }
    }
    /// Parse a possibly schema-qualified name: `ident (. ident)*`.
    fn parse_ident_path(&mut self, dialect: Dialect) -> Vec<String> {
        let mut parts = Vec::new();
        loop {
            match self.parse_ident(dialect) {
                Some(p) => parts.push(p),
                None => break,
            }
            self.skip_ws();
            if self.peek() == Some(b'.') {
                self.i += 1;
                continue;
            }
            break;
        }
        parts
    }
}

/// Find the index of the `)` matching the `(` at `open`, scanning
/// with quote awareness. Returns None if unbalanced.
fn find_matching_paren(s: &str, open: usize, dialect: Dialect) -> Option<usize> {
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                i = skip_quoted_str(s, i, b'\'', dialect == Dialect::MySql);
            }
            b'"' => {
                i = skip_quoted_str(s, i, b'"', dialect == Dialect::MySql);
            }
            b'`' if dialect == Dialect::MySql => {
                i = skip_quoted_str(s, i, b'`', false);
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Given the index of an opening quote, return the index just past
/// the closing quote (or end of input).
fn skip_quoted_str(s: &str, start: usize, quote: u8, backslash: bool) -> usize {
    let b = s.as_bytes();
    let mut i = start + 1;
    while i < b.len() {
        let c = b[i];
        if backslash && c == b'\\' {
            i += 2;
            continue;
        }
        if c == quote {
            if b.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    i
}

/// Split `s` at commas that sit at parenthesis depth 0, respecting
/// quoted strings/identifiers.
fn split_top_level(s: &str, dialect: Dialect) -> Vec<String> {
    let b = s.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'\'' => i = skip_quoted_str(s, i, b'\'', dialect == Dialect::MySql),
            b'"' => i = skip_quoted_str(s, i, b'"', dialect == Dialect::MySql),
            b'`' if dialect == Dialect::MySql => i = skip_quoted_str(s, i, b'`', false),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => {
                parts.push(s[start..i].to_string());
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    parts.push(s[start..].to_string());
    parts
}

// ---------------------------------------------------------------------------
// CREATE TABLE parsing
// ---------------------------------------------------------------------------

const CONSTRAINT_HEADS: &[&str] = &[
    "primary", "foreign", "unique", "check", "constraint", "key", "index", "fulltext", "spatial",
    "exclude", "like", "period",
];

const TYPE_STOP_WORDS: &[&str] = &[
    "not",
    "null",
    "default",
    "primary",
    "references",
    "unique",
    "check",
    "generated",
    "collate",
    "auto_increment",
    "comment",
    "on",
    "as",
    "stored",
    "virtual",
    "invisible",
    "visible",
    "constraint",
    "using",
    "srid",
    "charset",
];

struct TypePhrase {
    phrase: String,
    paren: Option<String>,
    array: bool,
}

/// Extract the type phrase from the text following a column name in a
/// CREATE TABLE definition: leading type words plus the first
/// parenthesized group, stopping at the first constraint keyword.
fn parse_type_phrase(rest: &str) -> TypePhrase {
    let b = rest.as_bytes();
    let mut words: Vec<String> = Vec::new();
    let mut paren: Option<String> = None;
    let mut array = false;
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'(' {
            match find_matching_paren(rest, i, Dialect::Pg) {
                Some(close) => {
                    if paren.is_none() {
                        paren = Some(rest[i + 1..close].to_string());
                    }
                    i = close + 1;
                }
                None => break,
            }
            continue;
        }
        if c == b'[' && b.get(i + 1) == Some(&b']') {
            array = true;
            i += 2;
            continue;
        }
        if c == b'\'' || c == b'"' || c == b'`' {
            break; // a string (e.g. in DEFAULT) — the type has ended
        }
        if is_ident_byte(c) {
            let start = i;
            while i < b.len() && is_ident_byte(b[i]) {
                i += 1;
            }
            let word = rest[start..i].to_lowercase();
            if TYPE_STOP_WORDS.contains(&word.as_str()) {
                break;
            }
            if word == "unsigned" || word == "zerofill" {
                continue;
            }
            if word == "character" {
                // MySQL column attribute `CHARACTER SET x` is not
                // part of the type; a following SET ends the type.
                let mut j = i;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                let w2start = j;
                while j < b.len() && is_ident_byte(b[j]) {
                    j += 1;
                }
                if rest[w2start..j].eq_ignore_ascii_case("set") {
                    break;
                }
            }
            words.push(word);
            continue;
        }
        break;
    }
    TypePhrase {
        phrase: words.join(" "),
        paren,
        array,
    }
}

fn parse_create_table(
    stmt: &str,
    dialect: Dialect,
    report: &mut Report,
) -> Option<(Vec<String>, Vec<Column>)> {
    let mut cur = Cur::new(stmt);
    if !cur.eat_word("CREATE") {
        return None;
    }
    let _ = cur.eat_word("TEMPORARY") || cur.eat_word("TEMP") || cur.eat_word("UNLOGGED");
    if !cur.eat_word("TABLE") {
        return None;
    }
    if cur.eat_word("IF") {
        cur.eat_word("NOT");
        cur.eat_word("EXISTS");
    }
    let path = cur.parse_ident_path(dialect);
    if path.is_empty() {
        report.warn("CREATE TABLE without a table name; skipped".to_string());
        return None;
    }
    cur.skip_ws();
    if cur.peek() != Some(b'(') {
        // CREATE TABLE ... AS / LIKE / PARTITION OF etc.
        report.warn(format!(
            "CREATE TABLE {} has no column list (AS/LIKE form); skipped",
            path.join(".")
        ));
        return None;
    }
    let open = cur.i;
    let close = match find_matching_paren(stmt, open, dialect) {
        Some(c) => c,
        None => {
            report.warn(format!(
                "CREATE TABLE {}: unbalanced parentheses; skipped",
                path.join(".")
            ));
            return None;
        }
    };
    let inner = &stmt[open + 1..close];
    let mut columns: Vec<Column> = Vec::new();
    for part in split_top_level(inner, dialect) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let first = part.as_bytes()[0];
        if first != b'"' && first != b'`' {
            let mut wc = Cur::new(part);
            let head = wc.read_word().to_lowercase();
            if CONSTRAINT_HEADS.contains(&head.as_str()) {
                continue; // table-level constraint / index definition
            }
        }
        let mut cc = Cur::new(part);
        let name = match cc.parse_ident(dialect) {
            Some(n) => n,
            None => {
                report.warn(format!(
                    "CREATE TABLE {}: could not parse a column definition '{part}'; skipped",
                    path.join(".")
                ));
                continue;
            }
        };
        let tp = parse_type_phrase(cc.rest());
        let (ty, warn) = map_type(dialect, &tp.phrase, tp.paren.as_deref(), tp.array);
        if let Some(w) = warn {
            report.warn(format!("{}.{}: {}", path.join("."), name, w));
        }
        columns.push(Column::new(name, ty));
    }
    if columns.is_empty() {
        report.warn(format!(
            "CREATE TABLE {}: no columns recognized; skipped",
            path.join(".")
        ));
        return None;
    }
    Some((path, columns))
}

// ---------------------------------------------------------------------------
// INSERT parsing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum StrFlavor {
    /// Standard SQL strings: '' doubling only.
    Plain,
    /// PostgreSQL E'...' strings: backslash escapes.
    PgE,
    /// MySQL strings: backslash escapes with MySQL specifics.
    MySql,
}

/// Parse a single-quoted string literal; the cursor must be at the
/// opening quote. Consumes through the closing quote.
fn parse_string(cur: &mut Cur, flavor: StrFlavor) -> String {
    debug_assert_eq!(cur.peek(), Some(b'\''));
    cur.i += 1;
    let mut out: Vec<u8> = Vec::new();
    while cur.i < cur.b.len() {
        let c = cur.b[cur.i];
        if flavor != StrFlavor::Plain && c == b'\\' && cur.i + 1 < cur.b.len() {
            let e = cur.b[cur.i + 1];
            cur.i += 2;
            match flavor {
                StrFlavor::PgE => match e {
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0C),
                    b'x' => {
                        let mut val: u32 = 0;
                        let mut n = 0;
                        while n < 2 {
                            match cur.b.get(cur.i).and_then(|h| (*h as char).to_digit(16)) {
                                Some(d) => {
                                    val = val * 16 + d;
                                    cur.i += 1;
                                    n += 1;
                                }
                                None => break,
                            }
                        }
                        out.push(val as u8);
                    }
                    b'0'..=b'7' => {
                        let mut val: u32 = (e - b'0') as u32;
                        let mut n = 1;
                        while n < 3 {
                            match cur.b.get(cur.i) {
                                Some(d @ b'0'..=b'7') => {
                                    val = val * 8 + (*d - b'0') as u32;
                                    cur.i += 1;
                                    n += 1;
                                }
                                _ => break,
                            }
                        }
                        out.push(val as u8);
                    }
                    b'u' | b'U' => {
                        let digits = if e == b'u' { 4 } else { 8 };
                        let mut val: u32 = 0;
                        let mut ok = true;
                        for _ in 0..digits {
                            match cur.b.get(cur.i).and_then(|h| (*h as char).to_digit(16)) {
                                Some(d) => {
                                    val = val * 16 + d;
                                    cur.i += 1;
                                }
                                None => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        match ok.then(|| char::from_u32(val)).flatten() {
                            Some(ch) => {
                                let mut buf = [0u8; 4];
                                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            }
                            None => out.push(b'?'),
                        }
                    }
                    other => out.push(other),
                },
                StrFlavor::MySql => match e {
                    b'0' => out.push(0),
                    b'b' => out.push(0x08),
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'Z' => out.push(0x1A),
                    b'%' | b'_' => {
                        out.push(b'\\');
                        out.push(e);
                    }
                    other => out.push(other),
                },
                StrFlavor::Plain => unreachable!(),
            }
            continue;
        }
        if c == b'\'' {
            if cur.b.get(cur.i + 1) == Some(&b'\'') {
                out.push(b'\'');
                cur.i += 2;
                continue;
            }
            cur.i += 1;
            return String::from_utf8_lossy(&out).into_owned();
        }
        out.push(c);
        cur.i += 1;
    }
    // Unterminated string: return what we have.
    String::from_utf8_lossy(&out).into_owned()
}

/// Capture a balanced `open ... close` span starting at the cursor
/// (which must be at `open`), respecting string literals. Returns
/// the raw source text including the delimiters.
fn capture_balanced(cur: &mut Cur, open: u8, close: u8, dialect: Dialect) -> String {
    let start = cur.i;
    let mut depth = 0usize;
    while cur.i < cur.b.len() {
        let c = cur.b[cur.i];
        match c {
            b'\'' => {
                let flavor = if dialect == Dialect::MySql {
                    StrFlavor::MySql
                } else {
                    StrFlavor::Plain
                };
                parse_string(cur, flavor);
            }
            b'"' | b'`' => {
                let end = skip_quoted_str(
                    std::str::from_utf8(cur.b).unwrap_or(""),
                    cur.i,
                    c,
                    dialect == Dialect::MySql,
                );
                cur.i = end;
            }
            _ if c == open => {
                depth += 1;
                cur.i += 1;
            }
            _ if c == close => {
                depth -= 1;
                cur.i += 1;
                if depth == 0 {
                    break;
                }
            }
            _ => cur.i += 1,
        }
    }
    String::from_utf8_lossy(&cur.b[start..cur.i]).into_owned()
}

/// Skip `::type` casts following a value.
fn skip_casts(cur: &mut Cur) {
    loop {
        let save = cur.i;
        cur.skip_ws();
        if !cur.rest().starts_with("::") {
            cur.i = save;
            return;
        }
        cur.i += 2;
        // Type reference: identifier path, optional (args), optional
        // []s, and multi-word forms like `without time zone`.
        let _ = cur.parse_ident(cur_dialect(cur));
        loop {
            cur.skip_ws();
            if cur.peek() == Some(b'(') {
                let _ = capture_balanced(cur, b'(', b')', cur_dialect(cur));
                continue;
            }
            if cur.peek() == Some(b'[') && cur.b.get(cur.i + 1) == Some(&b']') {
                cur.i += 2;
                continue;
            }
            let save2 = cur.i;
            let w = cur.read_word().to_lowercase();
            if ["without", "with", "time", "zone", "varying", "precision"].contains(&w.as_str()) {
                continue;
            }
            cur.i = save2;
            break;
        }
    }
}

// The cursor does not carry the dialect; value parsing passes it
// explicitly where needed. For skip_casts we only need identifier
// rules, where PG folding is harmless on type names.
fn cur_dialect(_cur: &Cur) -> Dialect {
    Dialect::Pg
}

fn parse_value(cur: &mut Cur, dialect: Dialect) -> Result<RawVal, String> {
    cur.skip_ws();
    let start = cur.i;
    let c = match cur.peek() {
        None => return Err("unexpected end of statement in value".to_string()),
        Some(c) => c,
    };
    let mut val = match c {
        b'\'' => {
            let flavor = if dialect == Dialect::MySql {
                StrFlavor::MySql
            } else {
                StrFlavor::Plain
            };
            RawVal::Text(parse_string(cur, flavor))
        }
        b'$' if dialect == Dialect::Pg => {
            // Dollar-quoted string: $tag$ ... $tag$
            let rest = cur.rest();
            let after = &rest[1..];
            match after.find('$') {
                Some(tag_end) => {
                    let tag = &after[..tag_end];
                    let delim = format!("${tag}$");
                    let body_start = start + delim.len();
                    match cur.b[body_start..]
                        .windows(delim.len())
                        .position(|w| w == delim.as_bytes())
                    {
                        Some(pos) => {
                            let body = String::from_utf8_lossy(
                                &cur.b[body_start..body_start + pos],
                            )
                            .into_owned();
                            cur.i = body_start + pos + delim.len();
                            RawVal::Text(body)
                        }
                        None => return Err("unterminated dollar-quoted string".to_string()),
                    }
                }
                None => return Err("bad dollar-quoted string".to_string()),
            }
        }
        b'0'..=b'9' | b'+' | b'-' | b'.' => {
            // MySQL hexadecimal literal 0x....
            if c == b'0' && matches!(cur.b.get(cur.i + 1), Some(b'x') | Some(b'X')) {
                cur.i += 2;
                let hs = cur.i;
                while cur.i < cur.b.len() && (cur.b[cur.i] as char).is_ascii_hexdigit() {
                    cur.i += 1;
                }
                RawVal::Hex(cur.rest_from(hs))
            } else {
                parse_number(cur)?
            }
        }
        _ if c == b'_' && dialect == Dialect::MySql => {
            // Character-set introducer: _binary '...', _utf8 '...'
            while cur.i < cur.b.len() && is_ident_byte(cur.b[cur.i]) {
                cur.i += 1;
            }
            cur.skip_ws();
            if cur.peek() == Some(b'\'') {
                RawVal::Text(parse_string(cur, StrFlavor::MySql))
            } else {
                return Err("introducer without a string literal".to_string());
            }
        }
        _ if c.is_ascii_alphabetic() => {
            // Prefixed literals: E'...', B'...', X'...', N'...'
            let next = cur.b.get(cur.i + 1).copied();
            if next == Some(b'\'')
                && matches!(c, b'E' | b'e' | b'B' | b'b' | b'X' | b'x' | b'N' | b'n')
            {
                cur.i += 1; // consume the prefix letter
                match c {
                    b'E' | b'e' => RawVal::Text(parse_string(cur, StrFlavor::PgE)),
                    b'B' | b'b' => RawVal::Text(parse_string(cur, StrFlavor::Plain)),
                    b'X' | b'x' => RawVal::Hex(parse_string(cur, StrFlavor::Plain)),
                    _ => {
                        let flavor = if dialect == Dialect::MySql {
                            StrFlavor::MySql
                        } else {
                            StrFlavor::Plain
                        };
                        RawVal::Text(parse_string(cur, flavor))
                    }
                }
            } else {
                let word = cur.read_word();
                match word.to_uppercase().as_str() {
                    "NULL" => RawVal::Null,
                    "TRUE" => RawVal::Bool(true),
                    "FALSE" => RawVal::Bool(false),
                    "DATE" | "TIME" | "TIMESTAMP" => {
                        cur.skip_ws();
                        if cur.peek() == Some(b'\'') {
                            let flavor = if dialect == Dialect::MySql {
                                StrFlavor::MySql
                            } else {
                                StrFlavor::Plain
                            };
                            RawVal::Text(parse_string(cur, flavor))
                        } else {
                            RawVal::Text(word)
                        }
                    }
                    "ARRAY" => {
                        cur.skip_ws();
                        if cur.peek() == Some(b'[') {
                            let raw = capture_balanced(cur, b'[', b']', dialect);
                            RawVal::Text(format!("ARRAY{raw}"))
                        } else {
                            RawVal::Text(word)
                        }
                    }
                    _ => {
                        cur.skip_ws();
                        if cur.peek() == Some(b'(') {
                            // Function call or similar expression:
                            // keep the raw source text.
                            let _ = capture_balanced(cur, b'(', b')', dialect);
                            RawVal::Text(
                                String::from_utf8_lossy(&cur.b[start..cur.i]).into_owned(),
                            )
                        } else {
                            RawVal::Text(word)
                        }
                    }
                }
            }
        }
        other => {
            return Err(format!(
                "unexpected character '{}' in value",
                other as char
            ))
        }
    };
    // Normalize: a Text that came from a bit-string literal for a
    // MySQL BIT column etc. needs no special handling here; casts
    // may follow any value.
    skip_casts(cur);
    Ok(std::mem::replace(&mut val, RawVal::Null))
}

fn parse_number(cur: &mut Cur) -> Result<RawVal, String> {
    let start = cur.i;
    if matches!(cur.peek(), Some(b'+') | Some(b'-')) {
        cur.i += 1;
    }
    let mut seen_dot = false;
    let mut seen_exp = false;
    while cur.i < cur.b.len() {
        let c = cur.b[cur.i];
        match c {
            b'0'..=b'9' => cur.i += 1,
            b'.' if !seen_dot && !seen_exp => {
                seen_dot = true;
                cur.i += 1;
            }
            b'e' | b'E' if !seen_exp => {
                seen_exp = true;
                cur.i += 1;
                if matches!(cur.peek(), Some(b'+') | Some(b'-')) {
                    cur.i += 1;
                }
            }
            _ => break,
        }
    }
    let text = cur.rest_from(start);
    if !seen_dot && !seen_exp {
        if let Ok(n) = text.parse::<i64>() {
            return Ok(RawVal::Int(n));
        }
        if let Ok(u) = text.parse::<u64>() {
            if u <= i64::MAX as u64 {
                return Ok(RawVal::Int(u as i64));
            }
        }
    }
    text
        .parse::<f64>()
        .map(RawVal::Float)
        .map_err(|_| format!("bad number '{text}'"))
}

struct ParsedInsert {
    path: Vec<String>,
    columns: Option<Vec<String>>,
    rows: Vec<Vec<RawVal>>,
}

fn parse_insert(stmt: &str, dialect: Dialect) -> Result<Option<ParsedInsert>, String> {
    let mut cur = Cur::new(stmt);
    if !(cur.eat_word("INSERT") || cur.eat_word("REPLACE")) {
        return Ok(None);
    }
    // MySQL modifiers.
    for m in ["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE"] {
        cur.eat_word(m);
    }
    cur.eat_word("INTO");
    let path = cur.parse_ident_path(dialect);
    if path.is_empty() {
        return Err("INSERT without a table name".to_string());
    }
    cur.skip_ws();
    let mut columns = None;
    if cur.peek() == Some(b'(') {
        let open = cur.i;
        let close = find_matching_paren(stmt, open, dialect)
            .ok_or_else(|| "INSERT: unbalanced column list".to_string())?;
        let inner = &stmt[open + 1..close];
        let mut cols = Vec::new();
        for part in split_top_level(inner, dialect) {
            let mut cc = Cur::new(part.trim());
            match cc.parse_ident(dialect) {
                Some(n) => cols.push(n),
                None => return Err(format!("INSERT: bad column name in '{part}'")),
            }
        }
        columns = Some(cols);
        cur.i = close + 1;
    }
    if !(cur.eat_word("VALUES") || cur.eat_word("VALUE")) {
        // INSERT ... SELECT / INSERT ... SET / DEFAULT VALUES: not
        // produced by the dump tools for data; skip.
        return Ok(None);
    }
    let mut rows = Vec::new();
    loop {
        cur.skip_ws();
        if cur.peek() != Some(b'(') {
            break;
        }
        cur.i += 1;
        let mut vals = Vec::new();
        loop {
            let v = parse_value(&mut cur, dialect)?;
            vals.push(v);
            cur.skip_ws();
            match cur.peek() {
                Some(b',') => {
                    cur.i += 1;
                }
                Some(b')') => {
                    cur.i += 1;
                    break;
                }
                other => {
                    return Err(format!(
                        "INSERT: expected ',' or ')' in row, found {:?}",
                        other.map(|c| c as char)
                    ))
                }
            }
        }
        rows.push(vals);
        // Another tuple follows iff the next ',' leads to a '('.
        let save = cur.i;
        cur.skip_ws();
        if cur.peek() == Some(b',') {
            cur.i += 1;
            cur.skip_ws();
            if cur.peek() == Some(b'(') {
                continue;
            }
        }
        cur.i = save;
        break;
    }
    Ok(Some(ParsedInsert {
        path,
        columns,
        rows,
    }))
}

// ---------------------------------------------------------------------------
// COPY (PostgreSQL) header parsing and data unescaping
// ---------------------------------------------------------------------------

struct CopyHeader {
    path: Vec<String>,
    columns: Option<Vec<String>>,
    to_stdout: bool,
}

fn parse_copy_header(stmt: &str, dialect: Dialect) -> Option<CopyHeader> {
    let mut cur = Cur::new(stmt);
    if !cur.eat_word("COPY") {
        return None;
    }
    let path = cur.parse_ident_path(dialect);
    if path.is_empty() {
        return None;
    }
    cur.skip_ws();
    let mut columns = None;
    if cur.peek() == Some(b'(') {
        let open = cur.i;
        let close = find_matching_paren(stmt, open, dialect)?;
        let inner = &stmt[open + 1..close];
        let mut cols = Vec::new();
        for part in split_top_level(inner, dialect) {
            let mut cc = Cur::new(part.trim());
            cols.push(cc.parse_ident(dialect)?);
        }
        columns = Some(cols);
        cur.i = close + 1;
    }
    let to_stdout = if cur.eat_word("FROM") {
        false
    } else if cur.eat_word("TO") {
        true
    } else {
        return None;
    };
    Some(CopyHeader {
        path,
        columns,
        to_stdout,
    })
}

/// Unescape one COPY text-format field (the caller has already
/// handled the exact `\N` NULL marker).
fn copy_unescape(field: &[u8]) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(field.len());
    let mut i = 0usize;
    while i < field.len() {
        let c = field[i];
        if c != b'\\' || i + 1 >= field.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let e = field[i + 1];
        i += 2;
        match e {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0C),
            b'v' => out.push(0x0B),
            b'x' => {
                let mut val: u32 = 0;
                let mut n = 0;
                while n < 2 {
                    match field.get(i).and_then(|h| (*h as char).to_digit(16)) {
                        Some(d) => {
                            val = val * 16 + d;
                            i += 1;
                            n += 1;
                        }
                        None => break,
                    }
                }
                out.push(val as u8);
            }
            b'0'..=b'7' => {
                let mut val: u32 = (e - b'0') as u32;
                let mut n = 1;
                while n < 3 {
                    match field.get(i) {
                        Some(d @ b'0'..=b'7') => {
                            val = val * 8 + (*d - b'0') as u32;
                            i += 1;
                            n += 1;
                        }
                        _ => break,
                    }
                }
                out.push(val as u8);
            }
            other => out.push(other),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Conversion from raw literals to typed Omoikane values
// ---------------------------------------------------------------------------

fn convert(raw: &RawVal, ty: ColType) -> Result<Value, String> {
    Ok(match (raw, ty) {
        (RawVal::Null, _) => Value::Null,
        (RawVal::Int(n), ColType::Int) => Value::Int(*n),
        (RawVal::Int(n), ColType::Float) => Value::Float(*n as f64),
        (RawVal::Int(n), ColType::Text) => Value::Text(n.to_string()),
        (RawVal::Int(n), ColType::Bool) => Value::Bool(*n != 0),
        (RawVal::Int(n), ColType::Timestamp) => Value::Timestamp(*n),
        (RawVal::Int(n), ColType::Json) => Value::Json(n.to_string()),
        (RawVal::Float(x), ColType::Float) => Value::Float(*x),
        (RawVal::Float(x), ColType::Int) => {
            if x.fract() == 0.0 && *x >= i64::MIN as f64 && *x <= i64::MAX as f64 {
                Value::Int(*x as i64)
            } else {
                return Err(format!("value {x} is not an integer"));
            }
        }
        (RawVal::Float(x), ColType::Text) => Value::Text(x.to_string()),
        (RawVal::Float(x), ColType::Json) => Value::Json(x.to_string()),
        (RawVal::Bool(b), ColType::Bool) => Value::Bool(*b),
        (RawVal::Bool(b), ColType::Int) => Value::Int(*b as i64),
        (RawVal::Bool(b), ColType::Text) => Value::Text(b.to_string()),
        (RawVal::Bool(b), ColType::Json) => Value::Json(b.to_string()),
        (RawVal::Hex(h), ColType::Text) => Value::Text(format!("0x{h}")),
        (RawVal::Hex(h), ColType::Int) => {
            let u = u64::from_str_radix(h, 16).map_err(|_| format!("bad hex value '{h}'"))?;
            if u <= i64::MAX as u64 {
                Value::Int(u as i64)
            } else {
                return Err(format!("hex value '{h}' overflows Int"));
            }
        }
        (RawVal::Text(t), ColType::Text) => Value::Text(t.clone()),
        (RawVal::Text(t), ColType::Json) => Value::Json(t.clone()),
        (RawVal::Text(t), ColType::Int) => {
            let t = t.trim();
            match t
                .parse::<i64>()
                .ok()
                .or_else(|| t.parse::<u64>().ok().filter(|u| *u <= i64::MAX as u64).map(|u| u as i64))
            {
                Some(n) => Value::Int(n),
                None => return Err(format!("value '{t}' is not an integer")),
            }
        }
        (RawVal::Text(t), ColType::Float) => match t.trim().parse::<f64>() {
            Ok(x) => Value::Float(x),
            Err(_) => {
                // PostgreSQL prints Infinity / NaN in COPY and dumps.
                match t.trim() {
                    "Infinity" => Value::Float(f64::INFINITY),
                    "-Infinity" => Value::Float(f64::NEG_INFINITY),
                    "NaN" => Value::Float(f64::NAN),
                    _ => return Err(format!("value '{t}' is not a number")),
                }
            }
        },
        (RawVal::Text(t), ColType::Bool) => match t.trim().to_ascii_lowercase().as_str() {
            "t" | "true" | "yes" | "y" | "on" | "1" => Value::Bool(true),
            "f" | "false" | "no" | "n" | "off" | "0" => Value::Bool(false),
            _ => return Err(format!("value '{t}' is not a boolean")),
        },
        (RawVal::Text(t), ColType::Timestamp) => Value::Timestamp(parse_timestamp(t)?),
        (raw, ColType::Vector(_)) => {
            return Err(format!(
                "cannot import {} values into a Vector column",
                raw.type_name()
            ))
        }
        (raw, ty) => {
            return Err(format!(
                "cannot convert {} to {}",
                raw.type_name(),
                ty.name()
            ))
        }
    })
}

impl RawVal {
    fn type_name(&self) -> &'static str {
        match self {
            RawVal::Null => "NULL",
            RawVal::Int(_) => "integer",
            RawVal::Float(_) => "float",
            RawVal::Text(_) => "text",
            RawVal::Bool(_) => "boolean",
            RawVal::Hex(_) => "hex",
        }
    }
}

// ---------------------------------------------------------------------------
// Importer: owns the destination DB and the name/schema bookkeeping
// ---------------------------------------------------------------------------

struct Importer {
    db: Db,
    schemas: HashMap<String, Vec<Column>>,
    /// "schema.table" (as written in the dump) -> Omoikane table name.
    name_map: HashMap<String, String>,
    report: Report,
}

impl Importer {
    fn new(db: Db) -> Result<Self, String> {
        let mut schemas = HashMap::new();
        for name in db.table_names() {
            if let Some(cols) = db.schema(&name) {
                schemas.insert(name, cols);
            }
        }
        Ok(Importer {
            db,
            schemas,
            name_map: HashMap::new(),
            report: Report::default(),
        })
    }

    fn resolve(&self, path: &[String]) -> Option<String> {
        let key = path.join(".");
        if let Some(name) = self.name_map.get(&key) {
            return Some(name.clone());
        }
        let last = path.last()?;
        if self.schemas.contains_key(last) {
            return Some(last.clone());
        }
        None
    }

    fn create_table(
        &mut self,
        path: &[String],
        columns: Vec<Column>,
    ) -> Result<String, String> {
        let key = path.join(".");
        if let Some(existing) = self.name_map.get(&key) {
            return Err(format!("table {key} was already created (as {existing})"));
        }
        let last = path.last().cloned().unwrap_or_default();
        let mut name = last.clone();
        if self.schemas.contains_key(&name) {
            // Schema collision: public.users vs archive.users.
            name = path.join("_");
            if self.schemas.contains_key(&name) {
                return Err(format!(
                    "table name collision for {key}: both '{last}' and '{name}' exist"
                ));
            }
            self.report.warn(format!(
                "table {key} collides with an existing table; imported as '{name}'"
            ));
        }
        self.db
            .create_table(&name, columns.clone())
            .map_err(|e| e.to_string())?;
        self.schemas.insert(name.clone(), columns);
        self.name_map.insert(key, name.clone());
        self.report.tables.entry(name.clone()).or_default();
        Ok(name)
    }

    fn insert_rows(
        &mut self,
        table: &str,
        col_names: Option<&[String]>,
        rows: Vec<Vec<RawVal>>,
    ) {
        let schema = match self.schemas.get(table) {
            Some(s) => s.clone(),
            None => {
                self.report
                    .warn(format!("INSERT into unknown table '{table}'; rows skipped"));
                self.report.stat(table).skipped += rows.len() as u64;
                return;
            }
        };
        for row in rows {
            let mut values = vec![Value::Null; schema.len()];
            let mut shape_ok = true;
            match col_names {
                Some(names) => {
                    if names.len() != row.len() {
                        shape_ok = false;
                    } else {
                        for (name, raw) in names.iter().zip(row.iter()) {
                            match schema.iter().position(|c| &c.name == name) {
                                Some(idx) => {
                                    values[idx] = self.convert_value(table, name, raw, schema[idx].ty)
                                }
                                None => {
                                    self.report.warn(format!(
                                        "INSERT into {table}: unknown column '{name}'; row skipped"
                                    ));
                                    shape_ok = false;
                                    break;
                                }
                            }
                        }
                    }
                }
                None => {
                    if row.len() != schema.len() {
                        shape_ok = false;
                    } else {
                        for (idx, raw) in row.iter().enumerate() {
                            let (name, ty) = (schema[idx].name.clone(), schema[idx].ty);
                            values[idx] = self.convert_value(table, &name, raw, ty);
                        }
                    }
                }
            }
            if !shape_ok {
                self.report.stat(table).skipped += 1;
                self.report.warn(format!(
                    "INSERT into {table}: row has {} values for {} columns; row skipped",
                    row.len(),
                    col_names.map(|n| n.len()).unwrap_or(schema.len())
                ));
                continue;
            }
            match self.db.insert(table, values, "{}") {
                Ok(_) => self.report.stat(table).rows += 1,
                Err(e) => {
                    self.report.stat(table).skipped += 1;
                    self.report
                        .warn(format!("INSERT into {table} failed: {e}; row skipped"));
                }
            }
        }
    }

    fn convert_value(
        &mut self,
        table: &str,
        column: &str,
        raw: &RawVal,
        ty: ColType,
    ) -> Value {
        match convert(raw, ty) {
            Ok(v) => v,
            Err(e) => {
                self.report.stat(table).nulled += 1;
                self.report
                    .warn(format!("{table}.{column}: {e}; NULL stored"));
                Value::Null
            }
        }
    }

    fn print_summary(&self, source_desc: &str) {
        println!("import from {source_desc} complete");
        println!(
            "{:<24} {:>8} {:>8} {:>8}",
            "table", "rows", "nulled", "skipped"
        );
        let mut total_rows = 0u64;
        for (name, cols) in self.schemas.iter() {
            let st = self.report.tables.get(name);
            let (r, n, s) = st.map(|s| (s.rows, s.nulled, s.skipped)).unwrap_or((0, 0, 0));
            total_rows += r;
            println!("{:<24} {:>8} {:>8} {:>8}  ({} columns)", name, r, n, s, cols.len());
        }
        println!(
            "total rows: {total_rows}, warnings: {}, statements skipped: {}",
            self.report.warnings, self.report.statements_skipped
        );
    }
}

impl<'a> Cur<'a> {
    /// The text consumed between byte offset `from` and the current
    /// position.
    fn rest_from(&self, from: usize) -> String {
        String::from_utf8_lossy(&self.b[from..self.i]).into_owned()
    }
}

// ---------------------------------------------------------------------------
// CSV reading
// ---------------------------------------------------------------------------

struct CsvField {
    text: String,
    quoted: bool,
}

struct CsvReader<R: BufRead> {
    br: ByteReader<R>,
    delim: u8,
}

#[derive(Clone, Copy, PartialEq)]
enum CsvState {
    Start,
    Unquoted,
    Quoted,
    QuotedQuote,
}

impl<R: BufRead> CsvReader<R> {
    fn next_record(&mut self) -> std::io::Result<Option<Vec<CsvField>>> {
        let mut fields: Vec<CsvField> = Vec::new();
        let mut field: Vec<u8> = Vec::new();
        let mut quoted = false;
        let mut state = CsvState::Start;
        let mut any_input = false;
        macro_rules! end_field {
            () => {{
                fields.push(CsvField {
                    text: String::from_utf8_lossy(&field).into_owned(),
                    quoted,
                });
                field = Vec::new();
                quoted = false;
                state = CsvState::Start;
            }};
        }
        loop {
            let b = self.br.read_byte()?;
            match b {
                None => {
                    if !any_input && fields.is_empty() && field.is_empty() {
                        return Ok(None);
                    }
                    end_field!();
                    return Ok(Some(fields));
                }
                Some(c) => {
                    any_input = true;
                    match state {
                        CsvState::Start => match c {
                            b'"' => {
                                quoted = true;
                                state = CsvState::Quoted;
                            }
                            _ if c == self.delim => end_field!(),
                            b'\n' => {
                                end_field!();
                                return Ok(Some(fields));
                            }
                            b'\r' => {
                                if self.br.peek_byte()? == Some(b'\n') {
                                    self.br.read_byte()?;
                                }
                                end_field!();
                                return Ok(Some(fields));
                            }
                            _ => {
                                field.push(c);
                                state = CsvState::Unquoted;
                            }
                        },
                        CsvState::Unquoted => match c {
                            _ if c == self.delim => end_field!(),
                            b'\n' => {
                                end_field!();
                                return Ok(Some(fields));
                            }
                            b'\r' => {
                                if self.br.peek_byte()? == Some(b'\n') {
                                    self.br.read_byte()?;
                                }
                                end_field!();
                                return Ok(Some(fields));
                            }
                            _ => field.push(c),
                        },
                        CsvState::Quoted => match c {
                            b'"' => state = CsvState::QuotedQuote,
                            _ => field.push(c),
                        },
                        CsvState::QuotedQuote => match c {
                            b'"' => {
                                field.push(b'"');
                                state = CsvState::Quoted;
                            }
                            _ if c == self.delim => end_field!(),
                            b'\n' => {
                                end_field!();
                                return Ok(Some(fields));
                            }
                            b'\r' => {
                                if self.br.peek_byte()? == Some(b'\n') {
                                    self.br.read_byte()?;
                                }
                                end_field!();
                                return Ok(Some(fields));
                            }
                            _ => {
                                field.push(c);
                                state = CsvState::Quoted;
                            }
                        },
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Dump import driver
// ---------------------------------------------------------------------------

const IGNORED_HEADS: &[&str] = &[
    "SET", "ALTER", "DROP", "GRANT", "REVOKE", "COMMENT", "LOCK", "UNLOCK", "USE", "SELECT",
    "BEGIN", "COMMIT", "START", "DO", "ANALYZE", "VACUUM", "TRUNCATE", "CREATE", "PRAGMA",
    "SAVEPOINT", "RELEASE", "ROLLBACK", "CHECKPOINT", "REINDEX", "CLUSTER", "DISCARD", "LISTEN",
    "NOTIFY", "PREPARE", "EXECUTE", "DEALLOCATE", "DECLARE", "FETCH", "MOVE", "EXPLAIN", "SHOW",
    "RESET", "SECURITY", "VALUES",
];

fn is_create_table_stmt(stmt: &str) -> bool {
    let mut cur = Cur::new(stmt);
    if !cur.eat_word("CREATE") {
        return false;
    }
    let _ = cur.eat_word("TEMPORARY") || cur.eat_word("TEMP") || cur.eat_word("UNLOGGED");
    cur.eat_word("TABLE")
}

fn run_dump(input: &Path, output: &Path, dialect: Dialect, force: bool) -> Result<(), String> {
    if output.exists() && !force {
        return Err(format!(
            "destination already exists: {} (pass --force to overwrite)",
            output.display()
        ));
    }
    if output.exists() {
        std::fs::remove_file(output).map_err(|e| e.to_string())?;
    }
    let db = Db::open(output).map_err(|e| e.to_string())?;
    let mut importer = Importer::new(db)?;
    let file = File::open(input).map_err(|e| format!("cannot open {}: {e}", input.display()))?;
    let reader = BufReader::with_capacity(64 * 1024, file);
    let mut stmts = StmtReader::new(reader, dialect);

    while let Some(stmt) = stmts.next_statement().map_err(|e| e.to_string())? {
        let mut head_cur = Cur::new(&stmt);
        let head = head_cur.read_word().to_uppercase();
        match head.as_str() {
            "CREATE" if is_create_table_stmt(&stmt) => {
                match parse_create_table(&stmt, dialect, &mut importer.report) {
                    Some((path, columns)) => {
                        if let Err(e) = importer.create_table(&path, columns) {
                            importer
                                .report
                                .warn(format!("CREATE TABLE {}: {e}; skipped", path.join(".")));
                            importer.report.statements_skipped += 1;
                        }
                    }
                    None => {
                        importer.report.statements_skipped += 1;
                    }
                }
            }
            "INSERT" | "REPLACE" => match parse_insert(&stmt, dialect) {
                Ok(Some(ins)) => match importer.resolve(&ins.path) {
                    Some(name) => {
                        importer.insert_rows(&name, ins.columns.as_deref(), ins.rows)
                    }
                    None => {
                        let rows = ins.rows.len() as u64;
                        importer.report.warn(format!(
                            "INSERT into unknown table '{}' (no CREATE TABLE seen); {rows} row(s) skipped",
                            ins.path.join(".")
                        ));
                        importer.report.stat(&ins.path.join(".")).skipped += rows;
                    }
                },
                Ok(None) => {
                    importer.report.statements_skipped += 1;
                }
                Err(e) => {
                    importer
                        .report
                        .warn(format!("INSERT statement skipped: {e}"));
                    importer.report.statements_skipped += 1;
                }
            },
            "COPY" if dialect == Dialect::Pg => {
                let header = parse_copy_header(&stmt, dialect);
                match header {
                    Some(h) => {
                        let target = if h.to_stdout {
                            None
                        } else {
                            match importer.resolve(&h.path) {
                                Some(name) => Some(name),
                                None => {
                                    importer.report.warn(format!(
                                        "COPY into unknown table '{}' (no CREATE TABLE seen); data skipped",
                                        h.path.join(".")
                                    ));
                                    None
                                }
                            }
                        };
                        // Skip the rest of the COPY header line
                        // (the newline after `;`), then consume
                        // data lines up to the `\.` terminator no
                        // matter what, so the statement stream
                        // stays in sync.
                        stmts.finish_line().map_err(|e| e.to_string())?;
                        let mut terminated = false;
                        while let Some(line) =
                            stmts.read_copy_line().map_err(|e| e.to_string())?
                        {
                            if line == b"\\." {
                                terminated = true;
                                break;
                            }
                            if let Some(name) = &target {
                                process_copy_line(&mut importer, name, h.columns.as_deref(), &line);
                            }
                        }
                        if !terminated {
                            importer.report.warn(format!(
                                "COPY data for {} was not terminated by '\\.'",
                                h.path.join(".")
                            ));
                        }
                    }
                    None => {
                        importer
                            .report
                            .warn("COPY statement could not be parsed; skipped".to_string());
                        importer.report.statements_skipped += 1;
                    }
                }
            }
            h if IGNORED_HEADS.contains(&h) => {
                // Indexes, constraints, session settings, etc.
            }
            _ => {
                let preview: String = stmt.chars().take(60).collect();
                importer.report.warn(format!(
                    "unrecognized statement skipped: {preview}..."
                ));
                importer.report.statements_skipped += 1;
            }
        }
    }

    let created = importer.name_map.len();
    let total_rows: u64 = importer.report.tables.values().map(|s| s.rows).sum();
    importer.print_summary(&input.display().to_string());
    if created == 0 && total_rows == 0 {
        return Err(
            "nothing could be imported (no CREATE TABLE and no rows). \
             The file may be a data-only dump or not a pg_dump / mysqldump file."
                .to_string(),
        );
    }
    Ok(())
}

fn process_copy_line(
    importer: &mut Importer,
    table: &str,
    col_names: Option<&[String]>,
    line: &[u8],
) {
    let fields: Vec<&[u8]> = line.split(|c| *c == b'\t').collect();
    let raws: Vec<RawVal> = fields
        .iter()
        .map(|f| {
            if *f == b"\\N" {
                RawVal::Null
            } else {
                RawVal::Text(copy_unescape(f))
            }
        })
        .collect();
    importer.insert_rows(table, col_names, vec![raws]);
}

// ---------------------------------------------------------------------------
// CSV import driver
// ---------------------------------------------------------------------------

struct CsvOptions {
    table: String,
    columns: Option<String>,
    no_header: bool,
    delimiter: u8,
}

fn run_csv(input: &Path, output: &Path, opts: &CsvOptions, force: bool) -> Result<(), String> {
    if output.exists() && force {
        std::fs::remove_file(output).map_err(|e| e.to_string())?;
    }
    let db = Db::open(output).map_err(|e| e.to_string())?;
    let mut importer = Importer::new(db)?;
    if importer.schemas.contains_key(&opts.table) {
        return Err(format!(
            "table '{}' already exists in {} (import into a fresh file or use --force)",
            opts.table,
            output.display()
        ));
    }
    let file = File::open(input).map_err(|e| format!("cannot open {}: {e}", input.display()))?;
    let reader = BufReader::with_capacity(64 * 1024, file);
    let mut csv = CsvReader {
        br: ByteReader { r: reader },
        delim: opts.delimiter,
    };

    let header = if opts.no_header {
        None
    } else {
        Some(
            csv.next_record()
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "CSV file is empty".to_string())?,
        )
    };

    let columns: Vec<Column> = match &opts.columns {
        Some(spec) => {
            let mut cols = Vec::new();
            for part in spec.split(',') {
                let part = part.trim();
                let (name, ty) = part
                    .split_once(':')
                    .ok_or_else(|| format!("bad --columns entry '{part}' (want name:type)"))?;
                let ty = parse_type_spec(ty).ok_or_else(|| {
                    format!(
                        "unknown type in --columns entry '{part}' \
                         (use int, float, text, bool, timestamp, json)"
                    )
                })?;
                cols.push(Column::new(name.trim(), ty));
            }
            if let Some(h) = &header {
                if h.len() != cols.len() {
                    return Err(format!(
                        "CSV header has {} fields but --columns defines {}",
                        h.len(),
                        cols.len()
                    ));
                }
                let header_names: Vec<&str> = h.iter().map(|f| f.text.as_str()).collect();
                let spec_names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
                if header_names != spec_names {
                    importer.report.warn(format!(
                        "CSV header names {header_names:?} differ from --columns names {spec_names:?}; --columns wins"
                    ));
                }
            }
            cols
        }
        None => {
            let h = header
                .as_ref()
                .ok_or_else(|| "--columns is required with --no-header".to_string())?;
            let mut cols = Vec::new();
            for f in h {
                if f.text.is_empty() {
                    return Err("CSV header contains an empty column name".to_string());
                }
                cols.push(Column::new(f.text.clone(), ColType::Text));
            }
            cols
        }
    };

    let table = importer.create_table(&[opts.table.clone()], columns.clone())?;
    let mut line_no = if opts.no_header { 0 } else { 1 };
    while let Some(record) = csv.next_record().map_err(|e| e.to_string())? {
        line_no += 1;
        // Skip blank lines.
        if record.len() == 1 && record[0].text.is_empty() && !record[0].quoted {
            continue;
        }
        if record.len() != columns.len() {
            importer.report.stat(&table).skipped += 1;
            importer.report.warn(format!(
                "CSV line {line_no}: {} fields for {} columns; row skipped",
                record.len(),
                columns.len()
            ));
            continue;
        }
        let mut raws = Vec::with_capacity(record.len());
        for (field, col) in record.iter().zip(columns.iter()) {
            if !field.quoted && field.text.is_empty() {
                raws.push(RawVal::Null);
            } else if field.quoted && field.text.is_empty() && col.ty != ColType::Text {
                raws.push(RawVal::Null);
            } else {
                raws.push(RawVal::Text(field.text.clone()));
            }
        }
        importer.insert_rows(&table, None, vec![raws]);
    }
    importer.print_summary(&input.display().to_string());
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

const USAGE: &str = "usage:
  mikazuchi-dumpimport pgdump    <dump.sql> <out.omoikane> [--force]
  mikazuchi-dumpimport mysqldump <dump.sql> <out.omoikane> [--force]
  mikazuchi-dumpimport csv <file.csv> <out.omoikane> --table <name>
            --columns <name:type,...> [--no-header]
            [--delimiter <char|tab>] [--force]

CSV column types: int, float, text, bool, timestamp, json.
Without --columns, the CSV header row provides the column names and
every column is imported as text.";

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        return Err(USAGE.to_string());
    }
    let mode = args[1].as_str();
    let rest = &args[2..];
    let mut positional: Vec<&str> = Vec::new();
    let mut force = false;
    let mut table: Option<String> = None;
    let mut columns: Option<String> = None;
    let mut no_header = false;
    let mut delimiter: u8 = b',';
    let mut i = 0usize;
    while i < rest.len() {
        let a = rest[i].as_str();
        match a {
            "--force" => force = true,
            "--no-header" => no_header = true,
            "--table" => {
                i += 1;
                table = Some(rest.get(i).ok_or("--table needs a value")?.clone());
            }
            "--columns" => {
                i += 1;
                columns = Some(rest.get(i).ok_or("--columns needs a value")?.clone());
            }
            "--delimiter" => {
                i += 1;
                let v = rest.get(i).ok_or("--delimiter needs a value")?;
                delimiter = if v == "tab" {
                    b'\t'
                } else if v.chars().count() == 1 {
                    v.as_bytes()[0]
                } else {
                    return Err("--delimiter must be a single character or 'tab'".to_string());
                };
            }
            _ if a.starts_with("--") => {
                return Err(format!("unknown option: {a}\n{USAGE}"));
            }
            _ => positional.push(a),
        }
        i += 1;
    }
    if positional.len() != 2 {
        return Err(format!(
            "expected <input> and <out.omoikane> arguments\n{USAGE}"
        ));
    }
    let input = Path::new(positional[0]);
    let output = Path::new(positional[1]);
    if !input.exists() {
        return Err(format!("input not found: {}", input.display()));
    }
    match mode {
        "pgdump" => run_dump(input, output, Dialect::Pg, force),
        "mysqldump" => run_dump(input, output, Dialect::MySql, force),
        "csv" => {
            let table = table.ok_or_else(|| format!("csv mode needs --table\n{USAGE}"))?;
            run_csv(
                input,
                output,
                &CsvOptions {
                    table,
                    columns,
                    no_header,
                    delimiter,
                },
                force,
            )
        }
        other => Err(format!("unknown mode '{other}'\n{USAGE}")),
    }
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
