"""Minimal SQL dump / CSV table reader (Python standard library only).

Reads the row data of selected tables out of a pg_dump or mysqldump file,
or out of a directory of per-table CSV files.  This is a data extractor
for the Okuninushi migration tools, not a general SQL engine: it understands
the statement shapes pg_dump and mysqldump actually emit:

  * ``CREATE TABLE`` (used to learn column order when INSERT/COPY carry
    no column list, which is the mysqldump default)
  * ``INSERT INTO t [(cols)] VALUES (...), (...);`` with PostgreSQL
    ('' escaping, E'...' strings) and MySQL (backslash escaping) dialects
  * ``COPY t (cols) FROM stdin;`` blocks (tab separated, ``\\N`` = NULL)

Values are returned as Python str / int / float / None.  Timestamps come
back as strings in the dump's own format ("2024-01-02 03:04:05" possibly
with fractional seconds and/or a timezone suffix); normalising them is
the caller's job (see fetch_redmine_kb.py / fetch_redmine_wt.py).

Used by fetch_redmine_kb.py (redmine_knowledgebase plugin tables) and
fetch_redmine_wt.py (redmine_work_time plugin tables), whose data is not
reachable through the Redmine REST API.
"""

from __future__ import annotations

import csv
import os
import re

# ---------------------------------------------------------------------------
# Value literal scanning (INSERT ... VALUES)


def _scan_string(text: str, i: int, dialect: str) -> tuple[str, int]:
    """Scan a quoted string starting at text[i] == "'".

    Returns (value, index just past the closing quote).  Handles the
    '' escape in both dialects and backslash escapes in the mysql
    dialect (and in PostgreSQL E'...' strings, handled by the caller
    passing dialect="mysql"-style unescaping when the E prefix is seen).
    """
    assert text[i] == "'"
    i += 1
    out: list[str] = []
    n = len(text)
    while i < n:
        c = text[i]
        if c == "'":
            if i + 1 < n and text[i + 1] == "'":
                out.append("'")
                i += 2
                continue
            return "".join(out), i + 1
        if c == "\\" and dialect in ("mysql", "pg-e"):
            if i + 1 >= n:
                break
            nxt = text[i + 1]
            mapping = {
                "n": "\n",
                "t": "\t",
                "r": "\r",
                "0": "\0",
                "b": "\b",
                "Z": "\x1a",
            }
            out.append(mapping.get(nxt, nxt))
            i += 2
            continue
        out.append(c)
        i += 1
    raise ValueError("unterminated string literal")


def _parse_value(text: str, i: int, dialect: str):
    """Parse one literal at position i; return (value, next_index)."""
    n = len(text)
    while i < n and text[i] in " \t\r\n":
        i += 1
    if i >= n:
        raise ValueError("unexpected end of VALUES")
    # E'...' (PostgreSQL escape string) and b'...'/x'...' prefixes.
    if text[i] in "Ee" and i + 1 < n and text[i + 1] == "'":
        return _scan_string(text, i + 1, "pg-e")
    if text[i] == "'":
        return _scan_string(text, i, dialect)
    # Bare token: number, NULL, true/false, or a function call we keep raw.
    j = i
    depth = 0
    while j < n:
        c = text[j]
        if c == "(":
            depth += 1
        elif c == ")":
            if depth == 0:
                break
            depth -= 1
        elif c == "," and depth == 0:
            break
        j += 1
    token = text[i:j].strip()
    if token.upper() == "NULL":
        return None, j
    if token.upper() == "TRUE":
        return True, j
    if token.upper() == "FALSE":
        return False, j
    try:
        return int(token), j
    except ValueError:
        pass
    try:
        return float(token), j
    except ValueError:
        pass
    return token, j


def _parse_row(text: str, i: int, dialect: str):
    """Parse '(v, v, ...)' starting at text[i] == '('."""
    assert text[i] == "("
    i += 1
    row = []
    n = len(text)
    while True:
        while i < n and text[i] in " \t\r\n":
            i += 1
        if i < n and text[i] == ")":
            return row, i + 1
        value, i = _parse_value(text, i, dialect)
        row.append(value)
        while i < n and text[i] in " \t\r\n":
            i += 1
        if i < n and text[i] == ",":
            i += 1
            continue
        if i < n and text[i] == ")":
            return row, i + 1
        raise ValueError(f"unexpected character {text[i:i+1]!r} in VALUES row")


def _split_statements(sql: str) -> list[str]:
    """Split a dump into statements on top-level ';'.

    String- and comment-aware (single-quoted strings with '' escapes,
    backslash escapes inside strings, -- line comments, /* */ blocks).
    Dollar-quoted PostgreSQL bodies are not expected in data dumps of
    the tables we read; function definitions are skipped as statements
    we do not recognise anyway.
    """
    stmts: list[str] = []
    buf: list[str] = []
    i, n = 0, len(sql)
    while i < n:
        c = sql[i]
        if c == "'":
            _, j = _scan_string(sql, i, "mysql")
            buf.append(sql[i:j])
            i = j
            continue
        if c == "-" and sql[i : i + 2] == "--":
            j = sql.find("\n", i)
            i = n if j < 0 else j
            continue
        if c == "/" and sql[i : i + 2] == "/*":
            j = sql.find("*/", i + 2)
            i = n if j < 0 else j + 2
            continue
        if c == ";":
            buf.append(c)
            stmts.append("".join(buf))
            buf = []
            i += 1
            continue
        buf.append(c)
        i += 1
    tail = "".join(buf).strip()
    if tail:
        stmts.append(tail)
    return stmts


# ---------------------------------------------------------------------------
# COPY blocks (pg_dump)


def _copy_unescape(field: str):
    if field == r"\N":
        return None
    out: list[str] = []
    i, n = 0, len(field)
    while i < n:
        c = field[i]
        if c == "\\" and i + 1 < n:
            nxt = field[i + 1]
            mapping = {"n": "\n", "t": "\t", "r": "\r", "b": "\b", "f": "\f", "v": "\v"}
            if nxt in mapping:
                out.append(mapping[nxt])
            elif nxt.isdigit():
                j = i + 1
                while j < n and j < i + 4 and field[j].isdigit():
                    j += 1
                out.append(chr(int(field[i + 1 : j], 8)))
                i = j
                continue
            else:
                out.append(nxt)
            i += 2
            continue
        out.append(c)
        i += 1
    return "".join(out)


def _coerce(value):
    """COPY fields arrive as strings; recover int/float where lossless."""
    if value is None or not isinstance(value, str):
        return value
    if re.fullmatch(r"-?\d+", value):
        try:
            return int(value)
        except ValueError:
            return value
    if re.fullmatch(r"-?\d+\.\d+([eE][+-]?\d+)?", value):
        try:
            return float(value)
        except ValueError:
            return value
    if value == "t":
        return True
    if value == "f":
        return False
    return value


# ---------------------------------------------------------------------------
# Public API

_IDENT = r'(?:"([^"]+)"|`([^`]+)`|([A-Za-z_][\w$]*))'
_CREATE_RE = re.compile(
    r"CREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?" + _IDENT + r"(?:\." + _IDENT + r")?\s*\(",
    re.IGNORECASE,
)
_INSERT_RE = re.compile(
    r"INSERT\s+INTO\s+" + _IDENT + r"(?:\." + _IDENT + r")?\s*(\([^)]*\))?\s*VALUES\s*",
    re.IGNORECASE,
)
_COPY_RE = re.compile(
    r"COPY\s+" + _IDENT + r"(?:\." + _IDENT + r")?\s*\(([^)]*)\)\s*FROM\s+stdin\s*;",
    re.IGNORECASE,
)


def _ident_name(match: re.Match, base: int) -> str:
    for k in range(base, base + 3):
        if match.group(k):
            return match.group(k)
    return ""


def _table_of(match: re.Match) -> str:
    """Table name from a CREATE/INSERT/COPY match (schema-qualified ok)."""
    first = _ident_name(match, 1)
    second = _ident_name(match, 4)
    return second or first


def _parse_create_columns(stmt: str, start: int) -> list[str]:
    """Column names from a CREATE TABLE body starting after '('."""
    cols: list[str] = []
    i, n = start, len(stmt)
    depth = 1
    cur: list[str] = []

    def flush():
        text = "".join(cur).strip()
        if not text:
            return
        m = re.match(r'(?:"([^"]+)"|`([^`]+)`|([A-Za-z_][\w$]*))', text)
        if not m:
            return
        name = m.group(1) or m.group(2) or m.group(3)
        if name and name.upper() not in (
            "PRIMARY",
            "KEY",
            "UNIQUE",
            "CONSTRAINT",
            "INDEX",
            "FOREIGN",
            "CHECK",
        ):
            cols.append(name)

    while i < n and depth > 0:
        c = stmt[i]
        if c == "'":
            _, j = _scan_string(stmt, i, "mysql")
            cur.append(stmt[i:j])
            i = j
            continue
        if c == "(":
            depth += 1
        elif c == ")":
            depth -= 1
            if depth == 0:
                flush()
                break
        elif c == "," and depth == 1:
            flush()
            cur = []
            i += 1
            continue
        cur.append(c)
        i += 1
    return cols


def read_dump(path: str, wanted: set[str]) -> dict[str, list[dict]]:
    """Read the wanted tables out of a pg_dump / mysqldump file."""
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        sql = fh.read()
    dialect = (
        "mysql"
        if ("ENGINE=" in sql or re.search(r"`[A-Za-z_][\w$]*`", sql))
        else "pg"
    )
    tables: dict[str, list[dict]] = {name: [] for name in wanted}
    columns: dict[str, list[str]] = {}

    # COPY data is not part of the statement stream; handle it first by
    # scanning the raw text, then blank the data lines out so statement
    # splitting never sees them.
    def _copy_sub(match: re.Match) -> str:
        table = _table_of(match)
        if table in wanted:
            cols = [c.strip().strip('"').strip("`") for c in match.group(7).split(",")]
            columns[table] = cols
        # Mark every COPY block (wanted or not): data lines of tables we
        # do not read must still be consumed here, because leaving raw
        # TSV data (apostrophes, semicolons, quotes) in the statement
        # stream corrupts statement splitting downstream.
        return match.group(0) + "\n--MIKAZUCHI_COPY_START--\n"

    sql = _COPY_RE.sub(_copy_sub, sql)
    lines = sql.split("\n")
    in_copy: str | None = None
    kept: list[str] = []
    for line in lines:
        if line.strip() == "--MIKAZUCHI_COPY_START--":
            in_copy = _last_copy_table(kept)
            continue
        if in_copy is not None:
            if line.strip() == r"\.":
                in_copy = None
                continue
            if in_copy not in wanted:
                # Data of a table we do not read: discard the row.
                continue
            if line == "":
                # Blank separator line (from the marker insertion or
                # dump formatting); a real COPY row is never empty.
                continue
            fields = line.split("\t")
            cols = columns.get(in_copy, [])
            row = {}
            for idx, col in enumerate(cols):
                raw = fields[idx] if idx < len(fields) else None
                row[col] = _coerce(_copy_unescape(raw)) if raw is not None else None
            tables[in_copy].append(row)
            continue
        kept.append(line)
    sql = "\n".join(kept)

    for stmt in _split_statements(sql):
        head = stmt.lstrip()[:12].upper()
        if head.startswith("CREATE TABLE"):
            m = _CREATE_RE.search(stmt)
            if m:
                table = _table_of(m)
                if table in wanted:
                    columns[table] = _parse_create_columns(stmt, m.end())
            continue
        if head.startswith("INSERT INTO"):
            m = _INSERT_RE.search(stmt)
            if not m:
                continue
            table = _table_of(m)
            if table not in wanted:
                continue
            cols = None
            if m.group(7):
                cols = [c.strip().strip('"').strip("`") for c in m.group(7).strip("()").split(",")]
            cols = cols or columns.get(table)
            i = m.end()
            n = len(stmt)
            while i < n:
                while i < n and stmt[i] in " \t\r\n,":
                    i += 1
                if i >= n or stmt[i] == ";":
                    break
                if stmt[i] != "(":
                    break
                values, i = _parse_row(stmt, i, dialect)
                if cols and len(cols) == len(values):
                    tables[table].append(dict(zip(cols, values)))
                elif cols:
                    row = dict(zip(cols, values))
                    tables[table].append(row)
                else:
                    tables[table].append({str(k): v for k, v in enumerate(values)})
            continue
    return tables


def _last_copy_table(kept_lines: list[str]) -> str | None:
    for line in reversed(kept_lines):
        m = _COPY_RE.search(line)
        if m:
            return _table_of(m)
    return None


def read_csv_dir(directory: str, wanted: set[str]) -> dict[str, list[dict]]:
    """Read <table>.csv files (header row required) from a directory."""
    tables: dict[str, list[dict]] = {}
    for name in sorted(wanted):
        path = os.path.join(directory, f"{name}.csv")
        if not os.path.exists(path):
            tables[name] = []
            continue
        with open(path, "r", encoding="utf-8-sig", newline="") as fh:
            reader = csv.DictReader(fh)
            rows = []
            for raw in reader:
                row = {}
                for key, value in raw.items():
                    if key is None:
                        continue
                    if value == "" or value is None:
                        row[key] = None
                    else:
                        row[key] = _coerce(value)
                rows.append(row)
            tables[name] = rows
    return tables


def read_tables(source: str, wanted: set[str]) -> dict[str, list[dict]]:
    """Dispatch on the source: a directory means CSV files, a file a dump."""
    if os.path.isdir(source):
        return read_csv_dir(source, wanted)
    return read_dump(source, wanted)
