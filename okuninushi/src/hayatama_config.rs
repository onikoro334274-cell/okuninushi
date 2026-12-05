//! Parser and validator for `.okuninushi-ci.yml` (DESIGN.md 5.10,
//! docs/ci-design.md section 3).
//!
//! The existing flat YAML subset (plugins.rs) cannot express nested
//! maps and lists, so this module implements a small indent-aware
//! parser for exactly the CI grammar:
//!
//! - spaces only, 2 spaces per nesting level, tabs are an error
//! - `key: value` pairs, nested maps, `- item` lists (scalar items
//!   only), inline comma lists (`key: a, b`), double-quoted scalars,
//!   `#` comments, blank lines
//! - Inline lists `[a, b]` and bare comma lists are supported.
//! - Block scalars (`key: |` / `key: >`, with optional `-`/`+`
//!   chomping) ARE supported as map values: the indented lines below
//!   the key become one string. Blank lines inside a
//!   block are dropped by the line scan, and `#` comment stripping
//!   still applies per line, so block content should avoid relying
//!   on either.
//! - NOT supported (explicit errors): anchors/aliases, flow mappings
//!   (`{a: b}`), maps inside lists, single-quoted strings
//!
//! Parsing is a pure function: text in, `CiConfig` or a line-numbered
//! error out. Structural validation (known keys, limits, types) runs
//! on the parsed tree so every error can carry the offending line.

use std::fmt;

// ---------------------------------------------------------------- errors

#[derive(Debug, Clone, PartialEq)]
pub struct CiConfigError {
    pub line: usize,
    pub message: String,
}

impl CiConfigError {
    fn new(line: usize, message: impl Into<String>) -> Self {
        CiConfigError { line, message: message.into() }
    }
}

impl fmt::Display for CiConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for CiConfigError {}

// ---------------------------------------------------------------- syntax tree

#[derive(Debug, Clone, PartialEq)]
enum Scalar {
    Str(String),
    Int(i64),
    Bool(bool),
}

impl Scalar {
    /// The value as an environment-variable string.
    fn as_env_string(&self) -> String {
        match self {
            Scalar::Str(s) => s.clone(),
            Scalar::Int(n) => n.to_string(),
            Scalar::Bool(b) => b.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Node {
    Scalar(Scalar),
    /// A block scalar (`|` / `>`): the raw text and the line of the
    /// key that introduced it. Kept distinct from Scalar so the
    /// validator can accept multi-line strings exactly where they
    /// make sense (script / after_script) and treat the node as a
    /// plain string everywhere else.
    BlockScalar(String, usize),
    List(Vec<(Scalar, usize)>, usize), // (items, line of the list start)
    Map(Vec<(String, Node, usize)>, usize), // (entries, line of the map start)
}

impl Node {
    fn line(&self) -> usize {
        match self {
            Node::Scalar(_) => 0,
            Node::BlockScalar(_, l) => *l,
            Node::List(_, l) => *l,
            Node::Map(_, l) => *l,
        }
    }
}

// ---------------------------------------------------------------- line scan

struct Line {
    no: usize,
    indent: usize,
    text: String, // content after the indent, comment-stripped, trimmed
    /// The whole original line (leading spaces kept), comment-stripped
    /// and end-trimmed. Block scalars slice their content out of this
    /// so indentation deeper than the block's first line survives.
    raw: String,
}

/// Strip a trailing `#` comment that is not inside double quotes.
fn strip_comment(s: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => {
                // A comment starts at the beginning or after a space.
                if i == 0 || s.as_bytes()[i - 1] == b' ' {
                    return s[..i].trim_end();
                }
            }
            _ => {}
        }
    }
    s.trim_end()
}

fn scan_lines(text: &str) -> Result<Vec<Line>, CiConfigError> {
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let no = idx + 1;
        let mut indent = 0usize;
        for c in raw.chars() {
            match c {
                ' ' => indent += 1,
                '\t' => {
                    return Err(CiConfigError::new(
                        no,
                        "tabs are not allowed for indentation; use 2 spaces per level",
                    ));
                }
                _ => break,
            }
        }
        let content = strip_comment(&raw[indent..]).trim().to_string();
        if content.is_empty() {
            continue;
        }
        if indent % 2 != 0 {
            return Err(CiConfigError::new(
                no,
                "indentation must be a multiple of 2 spaces",
            ));
        }
        out.push(Line {
            no,
            indent,
            text: content,
            raw: strip_comment(raw).trim_end().to_string(),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------- parser

/// Deepest allowed indent: root map (0), section map (2), job map
/// (4), job sub-map / list items (6).
const MAX_INDENT: usize = 6;

struct Parser<'a> {
    lines: &'a [Line],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Line> {
        self.lines.get(self.pos)
    }

    /// Parse the block whose entries sit exactly at `indent`.
    fn parse_block(&mut self, indent: usize) -> Result<Node, CiConfigError> {
        let first = self.peek().ok_or_else(|| {
            CiConfigError::new(1, "unexpected end of file")
        })?;
        if first.indent != indent {
            return Err(CiConfigError::new(
                first.no,
                format!("expected indentation of {indent} spaces"),
            ));
        }
        if first.text.starts_with("- ") || first.text == "-" {
            self.parse_list(indent)
        } else {
            self.parse_map(indent)
        }
    }

    fn parse_list(&mut self, indent: usize) -> Result<Node, CiConfigError> {
        let start_line = self.peek().map(|l| l.no).unwrap_or(1);
        let mut items = Vec::new();
        while let Some(line) = self.peek() {
            if line.indent != indent {
                break;
            }
            let Some(rest) = line.text.strip_prefix('-') else {
                return Err(CiConfigError::new(
                    line.no,
                    "cannot mix list items and map entries at the same level",
                ));
            };
            let rest = rest.trim();
            if rest.is_empty() {
                return Err(CiConfigError::new(
                    line.no,
                    "empty list item (nested blocks in lists are not supported)",
                ));
            }
            // A `key:` shape inside a list item would be a map in a
            // list, which the grammar excludes. Only a bare-token key
            // counts (script lines routinely contain ": " inside
            // quoted or spaced text, e.g. `echo "a: b"`).
            if let Some((candidate, _)) = crate::sarutahiko::split_kv(rest) {
                let bare_key = !candidate.is_empty()
                    && candidate
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.');
                if bare_key {
                    return Err(CiConfigError::new(
                        line.no,
                        "maps inside lists are not supported",
                    ));
                }
            }
            let scalar = parse_scalar(rest, line.no)?;
            items.push((scalar, line.no));
            self.pos += 1;
        }
        Ok(Node::List(items, start_line))
    }

    fn parse_map(&mut self, indent: usize) -> Result<Node, CiConfigError> {
        let start_line = self.peek().map(|l| l.no).unwrap_or(1);
        let mut entries: Vec<(String, Node, usize)> = Vec::new();
        while let Some(line) = self.peek() {
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(CiConfigError::new(
                    line.no,
                    format!("unexpected indentation (expected {indent} spaces)"),
                ));
            }
            if line.text.starts_with("- ") || line.text == "-" {
                return Err(CiConfigError::new(
                    line.no,
                    "cannot mix list items and map entries at the same level",
                ));
            }
            let (key, value) = crate::sarutahiko::split_kv(&line.text).ok_or_else(|| {
                CiConfigError::new(line.no, "expected 'key: value'")
            })?;
            let key = key.trim().to_string();
            if key.is_empty() {
                return Err(CiConfigError::new(line.no, "empty key"));
            }
            if entries.iter().any(|(k, _, _)| *k == key) {
                return Err(CiConfigError::new(
                    line.no,
                    format!("duplicate key '{key}'"),
                ));
            }
            let line_no = line.no;
            self.pos += 1;
            let node = if is_block_indicator(value) {
                self.consume_block_scalar(indent, value, line_no)?
            } else if !value.is_empty() {
                parse_inline_value(value, line_no)?
            } else {
                // A nested block must follow at indent + 2.
                match self.peek() {
                    Some(next) if next.indent == indent + 2 => {
                        if indent + 2 > MAX_INDENT {
                            return Err(CiConfigError::new(
                                next.no,
                                "nesting is too deep",
                            ));
                        }
                        self.parse_block(indent + 2)?
                    }
                    Some(next) if next.indent > indent => {
                        return Err(CiConfigError::new(
                            next.no,
                            format!(
                                "expected indentation of {} spaces",
                                indent + 2
                            ),
                        ));
                    }
                    _ => {
                        return Err(CiConfigError::new(
                            line_no,
                            format!("key '{key}' has no value and no nested block"),
                        ));
                    }
                }
            };
            entries.push((key, node, line_no));
        }
        Ok(Node::Map(entries, start_line))
    }
}

/// The exact value strings that introduce a block scalar: `|`
/// (literal) and `>` (folded), each with an optional `-` (strip the
/// final newline) or `+` (keep; the line scan drops blank lines, so
/// it behaves like the plain form here) chomping indicator.
fn is_block_indicator(value: &str) -> bool {
    matches!(value, "|" | ">" | "|-" | ">-" | "|+" | ">+")
}

impl<'a> Parser<'a> {
    /// Consume the lines of a block scalar: every following line
    /// indented deeper than the key. The first content line fixes
    /// the block indentation; each line contributes its raw text
    /// past that indentation, so nesting inside the block (a shell
    /// heredoc, an indented code block) survives intact.
    fn consume_block_scalar(
        &mut self,
        key_indent: usize,
        indicator: &str,
        line_no: usize,
    ) -> Result<Node, CiConfigError> {
        let folded = indicator.starts_with('>');
        let strip_final = indicator.ends_with('-');
        let mut block_indent: Option<usize> = None;
        let mut parts: Vec<String> = Vec::new();
        while let Some(line) = self.peek() {
            if line.indent <= key_indent {
                break;
            }
            let bi = *block_indent.get_or_insert(line.indent);
            let cut = bi.min(line.indent);
            let content = if line.raw.len() >= cut {
                line.raw[cut..].to_string()
            } else {
                String::new()
            };
            parts.push(content);
            self.pos += 1;
        }
        if parts.is_empty() {
            return Err(CiConfigError::new(
                line_no,
                "block scalar has no content (indent the content below the key)",
            ));
        }
        let mut text = if folded {
            parts.join(" ")
        } else {
            parts.join("\n")
        };
        if !strip_final {
            text.push('\n');
        }
        Ok(Node::BlockScalar(text, line_no))
    }
}

/// Parse an inline (same-line) value: a scalar or a comma list.
fn parse_inline_value(value: &str, line: usize) -> Result<Node, CiConfigError> {
    let v = value.trim();
    if v.starts_with('{') {
        return Err(CiConfigError::new(
            line,
            "flow mappings ({...}) are not supported; use a block map",
        ));
    }
    if let Some(rest) = v.strip_prefix('[') {
        // Inline list: [a, b, c]. Items are plain scalars.
        let inner = rest.strip_suffix(']').ok_or_else(|| {
            CiConfigError::new(line, "inline list is missing its closing ']'")
        })?;
        let mut items = Vec::new();
        if !inner.trim().is_empty() {
            for part in inner.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    return Err(CiConfigError::new(line, "empty item in inline list"));
                }
                items.push((parse_scalar(part, line)?, line));
            }
        }
        return Ok(Node::List(items, line));
    }
    if v == "|" || v == ">" || v.starts_with("| ") || v.starts_with("> ") {
        return Err(CiConfigError::new(
            line,
            "a block scalar indicator (| or >) must be alone as the value, \
             with the content indented on the following lines",
        ));
    }
    if v.starts_with('&') || v.starts_with('*') {
        return Err(CiConfigError::new(
            line,
            "anchors and aliases (& / *) are not supported",
        ));
    }
    if !v.starts_with('"') && v.contains(',') {
        let mut items = Vec::new();
        for part in v.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return Err(CiConfigError::new(line, "empty item in comma list"));
            }
            items.push((parse_scalar(part, line)?, line));
        }
        return Ok(Node::List(items, line));
    }
    Ok(Node::Scalar(parse_scalar(v, line)?))
}

fn parse_scalar(text: &str, line: usize) -> Result<Scalar, CiConfigError> {
    let v = text.trim();
    if v.starts_with('"') {
        if v.len() < 2 || !v.ends_with('"') {
            return Err(CiConfigError::new(line, "unterminated double-quoted string"));
        }
        return Ok(Scalar::Str(crate::sarutahiko::unquote(v)));
    }
    if v.starts_with('\'') {
        return Err(CiConfigError::new(
            line,
            "single-quoted strings are not supported; use double quotes",
        ));
    }
    match v {
        "true" => return Ok(Scalar::Bool(true)),
        "false" => return Ok(Scalar::Bool(false)),
        _ => {}
    }
    if let Ok(n) = v.parse::<i64>() {
        return Ok(Scalar::Int(n));
    }
    Ok(Scalar::Str(v.to_string()))
}

// ---------------------------------------------------------------- config model

pub const MAX_JOBS: usize = 20;
pub const MAX_STAGES: usize = 10;
pub const MAX_SCRIPT_LINES: usize = 50;
pub const DEFAULT_TIMEOUT_MINUTES: i64 = 30;
pub const MAX_TIMEOUT_MINUTES: i64 = 120;

/// Artifact declaration of one job: paths (relative to
/// the checkout, glob patterns allowed) the runner uploads when the
/// job ends, and an optional expiry in days.
#[derive(Debug, Clone, PartialEq)]
pub struct CiArtifactsDef {
    pub paths: Vec<String>,
    pub expire_in_days: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CiJobDef {
    pub name: String,
    pub stage: String,
    pub script: Vec<String>,
    /// Cleanup commands run after the script, whatever its result.
    /// Their own exit codes never change the job result.
    pub after_script: Vec<String>,
    pub artifacts: Option<CiArtifactsDef>,
    /// Names of other jobs in the same pipeline whose artifacts
    /// this job downloads into its workspace after checkout and
    /// before its script runs. Empty = no downloads (the earlier
    /// behaviour: every job is an independent checkout).
    pub downloads: Vec<String>,
    pub timeout_minutes: Option<i64>,
    pub allow_failure: bool,
    pub branches: Option<Vec<String>>,
    pub branches_ignore: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
    /// 0-based position within the effective stage order.
    pub stage_index: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CiConfig {
    pub on_push: bool,
    pub on_pull_request: bool,
    /// Tag pushes (`on: [tag]`).
    pub on_tag: bool,
    /// Glob patterns for the tag event (top-level `tags:`); empty
    /// means every tag. Patterns use the branch-pattern syntax
    /// (`v*`, `release/*`, `*`).
    pub tag_patterns: Vec<String>,
    pub timeout_minutes: i64,
    pub variables: Vec<(String, String)>,
    /// Effective stage order (declared, or first-appearance order).
    pub stages: Vec<String>,
    pub jobs: Vec<CiJobDef>,
}

impl CiConfig {
    /// Whether this job runs for `branch` (include list first, then
    /// the ignore list).
    pub fn job_applies(job: &CiJobDef, branch: &str) -> bool {
        if let Some(include) = &job.branches {
            if !include.iter().any(|p| branch_matches(p, branch)) {
                return false;
            }
        }
        if let Some(ignore) = &job.branches_ignore {
            if ignore.iter().any(|p| branch_matches(p, branch)) {
                return false;
            }
        }
        true
    }

    pub fn jobs_for_branch(&self, branch: &str) -> Vec<&CiJobDef> {
        self.jobs.iter().filter(|j| Self::job_applies(j, branch)).collect()
    }

    /// Whether a tag push for `tag` triggers this config: the `tag`
    /// event must be enabled and, when `tags:` patterns are given,
    /// at least one must match.
    pub fn tag_applies(&self, tag: &str) -> bool {
        self.on_tag
            && (self.tag_patterns.is_empty()
                || self.tag_patterns.iter().any(|p| branch_matches(p, tag)))
    }
}

/// Branch pattern: exact match, a trailing `/*` prefix wildcard
/// (`release/*`), or `*` alone (everything).
pub fn branch_matches(pattern: &str, branch: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return branch.starts_with(prefix);
    }
    pattern == branch
}

// ---------------------------------------------------------------- validation

fn map_get<'a>(entries: &'a [(String, Node, usize)], key: &str) -> Option<&'a Node> {
    entries.iter().find(|(k, _, _)| k == key).map(|(_, n, _)| n)
}

fn map_line(entries: &[(String, Node, usize)], key: &str) -> usize {
    entries.iter().find(|(k, _, _)| k == key).map(|(_, _, l)| *l).unwrap_or(1)
}

fn as_scalar<'a>(node: &'a Node, what: &str) -> Result<&'a Scalar, CiConfigError> {
    match node {
        Node::Scalar(s) => Ok(s),
        _ => Err(CiConfigError::new(node.line(), format!("{what} must be a scalar value"))),
    }
}

fn scalar_list(node: &Node, what: &str) -> Result<Vec<(String, usize)>, CiConfigError> {
    match node {
        Node::Scalar(s) => Ok(vec![(s.as_env_string(), node.line())]),
        Node::BlockScalar(text, l) => Ok(vec![(text.trim().to_string(), *l)]),
        Node::List(items, _) => Ok(items
            .iter()
            .map(|(s, l)| (s.as_env_string(), *l))
            .collect()),
        Node::Map(_, l) => Err(CiConfigError::new(
            *l,
            format!("{what} must be a list of values"),
        )),
    }
}

/// The command lines of a `script` / `after_script` value: either a
/// list of one-line commands, or ONE block-scalar entry whose lines
/// the runner hands to a single shell invocation (so variables set
/// on one line are still there on the next — unlike list entries,
/// which each run in their own shell process).
fn script_lines(node: &Node, job: &str, key: &str) -> Result<Vec<String>, CiConfigError> {
    match node {
        Node::List(items, _) => {
            if items.len() > MAX_SCRIPT_LINES {
                return Err(CiConfigError::new(
                    node.line(),
                    format!("job '{job}': {key} must have at most {MAX_SCRIPT_LINES} lines"),
                ));
            }
            let mut out = Vec::new();
            for (s, l) in items {
                let line_text = s.as_env_string();
                if line_text.trim().is_empty() {
                    return Err(CiConfigError::new(
                        *l,
                        format!("job '{job}': {key} lines must not be empty"),
                    ));
                }
                out.push(line_text);
            }
            Ok(out)
        }
        Node::BlockScalar(text, _) => {
            let line_count = text.lines().filter(|l| !l.trim().is_empty()).count();
            if line_count == 0 {
                return Err(CiConfigError::new(
                    node.line(),
                    format!("job '{job}': {key} must not be empty"),
                ));
            }
            if line_count > MAX_SCRIPT_LINES {
                return Err(CiConfigError::new(
                    node.line(),
                    format!("job '{job}': {key} must have at most {MAX_SCRIPT_LINES} lines"),
                ));
            }
            Ok(vec![text.trim_end_matches('\n').to_string()])
        }
        _ => Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': {key} must be a list of command lines or a block scalar (|)"),
        )),
    }
}

fn flat_string_map(node: &Node, what: &str) -> Result<Vec<(String, String)>, CiConfigError> {
    match node {
        Node::Map(entries, _) => {
            let mut out = Vec::new();
            for (k, v, l) in entries {
                match v {
                    Node::Scalar(s) => out.push((k.clone(), s.as_env_string())),
                    Node::BlockScalar(text, _) => {
                        out.push((k.clone(), text.trim_end_matches('\n').to_string()))
                    }
                    _ => {
                        return Err(CiConfigError::new(
                            *l,
                            format!("{what}.{k} must be a scalar value"),
                        ))
                    }
                }
            }
            Ok(out)
        }
        _ => Err(CiConfigError::new(
            node.line(),
            format!("{what} must be a map of scalar values"),
        )),
    }
}

fn timeout_value(node: &Node, what: &str) -> Result<i64, CiConfigError> {
    match as_scalar(node, what)? {
        Scalar::Int(n) if (1..=MAX_TIMEOUT_MINUTES).contains(n) => Ok(*n),
        Scalar::Int(n) => Err(CiConfigError::new(
            node.line(),
            format!("{what} must be between 1 and {MAX_TIMEOUT_MINUTES} minutes (got {n})"),
        )),
        _ => Err(CiConfigError::new(
            node.line(),
            format!("{what} must be an integer number of minutes"),
        )),
    }
}

/// Parse and validate a `.okuninushi-ci.yml` document.
pub fn parse_config(text: &str) -> Result<CiConfig, CiConfigError> {
    let lines = scan_lines(text)?;
    if lines.is_empty() {
        return Err(CiConfigError::new(1, "the file is empty"));
    }
    let mut parser = Parser { lines: &lines, pos: 0 };
    let root = parser.parse_block(0)?;
    let Node::Map(top, _) = &root else {
        return Err(CiConfigError::new(
            root.line(),
            "the top level must be a map (key: value entries)",
        ));
    };

    const TOP_KEYS: &[&str] = &[
        "version", "on", "tags", "timeout", "variables", "stages", "jobs",
    ];
    for (k, _, l) in top {
        if !TOP_KEYS.contains(&k.as_str()) {
            return Err(CiConfigError::new(*l, format!("unknown top-level key '{k}'")));
        }
    }

    // version (required, only 1)
    let version_node = map_get(top, "version").ok_or_else(|| {
        CiConfigError::new(1, "missing required key 'version' (only version: 1 exists)")
    })?;
    let version_ok = match as_scalar(version_node, "version")? {
        Scalar::Int(1) => true,
        Scalar::Str(s) => s == "1",
        _ => false,
    };
    if !version_ok {
        return Err(CiConfigError::new(
            map_line(top, "version"),
            "only 'version: 1' is supported",
        ));
    }

    // on (default: push only)
    let (mut on_push, mut on_pull_request, mut on_tag) = (true, false, false);
    if let Some(on_node) = map_get(top, "on") {
        on_push = false;
        on_pull_request = false;
        for (event, l) in scalar_list(on_node, "on")? {
            match event.as_str() {
                "push" => on_push = true,
                "pull_request" => on_pull_request = true,
                "tag" => on_tag = true,
                other => {
                    return Err(CiConfigError::new(
                        l,
                        format!("unknown event '{other}' in 'on' (push / pull_request / tag)"),
                    ))
                }
            }
        }
    }

    // tags (glob filter for the tag event; empty = every tag)
    let mut tag_patterns: Vec<String> = Vec::new();
    if let Some(tags_node) = map_get(top, "tags") {
        for (pattern, l) in scalar_list(tags_node, "tags")? {
            if pattern.is_empty() {
                return Err(CiConfigError::new(l, "tag patterns must not be empty"));
            }
            tag_patterns.push(pattern);
        }
        if tag_patterns.len() > 20 {
            return Err(CiConfigError::new(
                tags_node.line(),
                "too many tag patterns (max 20)",
            ));
        }
    }

    // timeout (top-level default)
    let timeout_minutes = match map_get(top, "timeout") {
        Some(n) => timeout_value(n, "timeout")?,
        None => DEFAULT_TIMEOUT_MINUTES,
    };

    // variables
    let variables = match map_get(top, "variables") {
        Some(n) => flat_string_map(n, "variables")?,
        None => Vec::new(),
    };

    // stages (declared order; validated against jobs below)
    let declared_stages: Vec<String> = match map_get(top, "stages") {
        Some(n) => {
            let items = scalar_list(n, "stages")?;
            if items.len() > MAX_STAGES {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("too many stages (max {MAX_STAGES})"),
                ));
            }
            let mut seen: Vec<String> = Vec::new();
            for (s, l) in &items {
                if s.is_empty() {
                    return Err(CiConfigError::new(*l, "stage names must not be empty"));
                }
                if seen.contains(s) {
                    return Err(CiConfigError::new(*l, format!("duplicate stage '{s}'")));
                }
                seen.push(s.clone());
            }
            seen
        }
        None => Vec::new(),
    };

    // jobs (required)
    let jobs_node = map_get(top, "jobs").ok_or_else(|| {
        CiConfigError::new(1, "missing required key 'jobs'")
    })?;
    let Node::Map(job_entries, _) = jobs_node else {
        return Err(CiConfigError::new(jobs_node.line(), "'jobs' must be a map of job definitions"));
    };
    if job_entries.is_empty() || job_entries.len() > MAX_JOBS {
        return Err(CiConfigError::new(
            jobs_node.line(),
            format!("'jobs' must define between 1 and {MAX_JOBS} jobs"),
        ));
    }

    const JOB_KEYS: &[&str] = &[
        "stage",
        "script",
        "after_script",
        "artifacts",
        "downloads",
        "timeout",
        "allow_failure",
        "branches",
        "branches_ignore",
        "env",
    ];
    let mut jobs: Vec<CiJobDef> = Vec::new();
    for (name, job_node, job_line) in job_entries {
        let Node::Map(fields, _) = job_node else {
            return Err(CiConfigError::new(
                *job_line,
                format!("job '{name}' must be a map of settings"),
            ));
        };
        for (k, _, l) in fields {
            if !JOB_KEYS.contains(&k.as_str()) {
                return Err(CiConfigError::new(
                    *l,
                    format!("unknown key '{k}' in job '{name}'"),
                ));
            }
        }
        let stage = match map_get(fields, "stage") {
            Some(n) => match as_scalar(n, "stage")? {
                Scalar::Str(s) if !s.is_empty() => s.clone(),
                _ => {
                    return Err(CiConfigError::new(
                        map_line(fields, "stage"),
                        format!("job '{name}': stage must be a non-empty string"),
                    ))
                }
            },
            None => "test".to_string(),
        };
        let script_node = map_get(fields, "script").ok_or_else(|| {
            CiConfigError::new(*job_line, format!("job '{name}' is missing required key 'script'"))
        })?;
        if let Node::List(items, _) = script_node {
            if items.is_empty() {
                return Err(CiConfigError::new(
                    script_node.line(),
                    format!("job '{name}': script must have between 1 and {MAX_SCRIPT_LINES} lines"),
                ));
            }
        }
        let script = script_lines(script_node, name, "script")?;
        let after_script = match map_get(fields, "after_script") {
            Some(n) => script_lines(n, name, "after_script")?,
            None => Vec::new(),
        };
        let artifacts = match map_get(fields, "artifacts") {
            Some(n) => Some(parse_artifacts(n, name)?),
            None => None,
        };
        // downloads: names of sibling jobs whose artifacts this job
        // receives. The names are resolved against the full job set
        // after every job has been parsed (below).
        let mut downloads: Vec<String> = Vec::new();
        if let Some(n) = map_get(fields, "downloads") {
            for (d, l) in scalar_list(n, "downloads")? {
                if d.is_empty() {
                    return Err(CiConfigError::new(
                        l,
                        format!("job '{name}': downloads entries must not be empty"),
                    ));
                }
                if downloads.contains(&d) {
                    return Err(CiConfigError::new(
                        l,
                        format!("job '{name}': duplicate downloads entry '{d}'"),
                    ));
                }
                downloads.push(d);
            }
            if downloads.len() > 10 {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{name}': downloads must have at most 10 entries"),
                ));
            }
        }
        let timeout = match map_get(fields, "timeout") {
            Some(n) => Some(timeout_value(n, "timeout")?),
            None => None,
        };
        let allow_failure = match map_get(fields, "allow_failure") {
            Some(n) => match as_scalar(n, "allow_failure")? {
                Scalar::Bool(b) => *b,
                _ => {
                    return Err(CiConfigError::new(
                        map_line(fields, "allow_failure"),
                        format!("job '{name}': allow_failure must be true or false"),
                    ))
                }
            },
            None => false,
        };
        let branches = match map_get(fields, "branches") {
            Some(n) => Some(
                scalar_list(n, "branches")?.into_iter().map(|(s, _)| s).collect(),
            ),
            None => None,
        };
        let branches_ignore = match map_get(fields, "branches_ignore") {
            Some(n) => Some(
                scalar_list(n, "branches_ignore")?.into_iter().map(|(s, _)| s).collect(),
            ),
            None => None,
        };
        let env = match map_get(fields, "env") {
            Some(n) => flat_string_map(n, "env")?,
            None => Vec::new(),
        };
        jobs.push(CiJobDef {
            name: name.clone(),
            stage,
            script,
            after_script,
            artifacts,
            downloads,
            timeout_minutes: timeout,
            allow_failure,
            branches,
            branches_ignore,
            env,
            stage_index: 0,
        });
    }

    // downloads references resolve against the full job set: an
    // entry must name another job of this pipeline (a job cannot
    // download its own artifacts). Whether the named job actually
    // produced artifacts is a runtime question (see ci-guide.md).
    for j in &jobs {
        for d in &j.downloads {
            if *d == j.name {
                return Err(CiConfigError::new(
                    jobs_node.line(),
                    format!("job '{}': downloads cannot name the job itself", j.name),
                ));
            }
            if !jobs.iter().any(|o| o.name == *d) {
                return Err(CiConfigError::new(
                    jobs_node.line(),
                    format!("job '{}': downloads names unknown job '{d}'", j.name),
                ));
            }
        }
    }

    // Effective stage order: the declared list, or first-appearance
    // order of the jobs' stages.
    let stages = if declared_stages.is_empty() {
        let mut order: Vec<String> = Vec::new();
        for j in &jobs {
            if !order.contains(&j.stage) {
                order.push(j.stage.clone());
            }
        }
        order
    } else {
        for j in &jobs {
            if !declared_stages.contains(&j.stage) {
                return Err(CiConfigError::new(
                    jobs_node.line(),
                    format!(
                        "job '{}' uses stage '{}' which is not in the declared stages",
                        j.name, j.stage
                    ),
                ));
            }
        }
        declared_stages
    };
    for j in &mut jobs {
        j.stage_index = stages.iter().position(|s| *s == j.stage).unwrap_or(0);
    }

    Ok(CiConfig {
        on_push,
        on_pull_request,
        on_tag,
        tag_patterns,
        timeout_minutes,
        variables,
        stages,
        jobs,
    })
}

/// Parse one job's `artifacts:` map: `paths` (required list of
/// relative glob patterns) and `expire_in` (optional, days).
fn parse_artifacts(node: &Node, job: &str) -> Result<CiArtifactsDef, CiConfigError> {
    let Node::Map(entries, _) = node else {
        return Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': artifacts must be a map with 'paths' and optional 'expire_in'"),
        ));
    };
    for (k, _, l) in entries {
        if k != "paths" && k != "expire_in" {
            return Err(CiConfigError::new(
                *l,
                format!("unknown key '{k}' in artifacts of job '{job}' (paths / expire_in)"),
            ));
        }
    }
    let paths_node = map_get(entries, "paths").ok_or_else(|| {
        CiConfigError::new(node.line(), format!("job '{job}': artifacts.paths is required"))
    })?;
    let mut paths = Vec::new();
    for (p, l) in scalar_list(paths_node, "artifacts.paths")? {
        if p.is_empty() || p.starts_with('/') || p.split('/').any(|seg| seg == "..") {
            return Err(CiConfigError::new(
                l,
                format!("job '{job}': artifact paths must be relative and stay inside the checkout (got '{p}')"),
            ));
        }
        paths.push(p);
    }
    if paths.is_empty() || paths.len() > 20 {
        return Err(CiConfigError::new(
            paths_node.line(),
            format!("job '{job}': artifacts.paths must have between 1 and 20 entries"),
        ));
    }
    let expire_in_days = match map_get(entries, "expire_in") {
        Some(n) => match as_scalar(n, "expire_in")? {
            Scalar::Int(d) if (1..=365).contains(d) => Some(*d),
            Scalar::Int(d) => {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{job}': artifacts.expire_in must be between 1 and 365 days (got {d})"),
                ))
            }
            _ => {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{job}': artifacts.expire_in must be an integer number of days"),
                ))
            }
        },
        None => None,
    };
    Ok(CiArtifactsDef { paths, expire_in_days })
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
version: 1
on:
  - push
  - pull_request
timeout: 30
variables:
  GREETING: hello
stages:
  - build
  - test
jobs:
  compile:
    stage: build
    script:
      - echo building
      - make all
  unit:
    stage: test
    script:
      - make test
    allow_failure: true
    branches:
      - main
      - release/*
    env:
      VERBOSE: \"1\"
";

    #[test]
    fn parses_the_sample() {
        let cfg = parse_config(SAMPLE).expect("sample parses");
        assert!(cfg.on_push && cfg.on_pull_request);
        assert_eq!(cfg.timeout_minutes, 30);
        assert_eq!(cfg.variables, vec![("GREETING".to_string(), "hello".to_string())]);
        assert_eq!(cfg.stages, vec!["build".to_string(), "test".to_string()]);
        assert_eq!(cfg.jobs.len(), 2);
        let compile = &cfg.jobs[0];
        assert_eq!(compile.name, "compile");
        assert_eq!(compile.stage_index, 0);
        assert_eq!(compile.script, vec!["echo building".to_string(), "make all".to_string()]);
        let unit = &cfg.jobs[1];
        assert!(unit.allow_failure);
        assert_eq!(unit.stage_index, 1);
        assert_eq!(unit.env, vec![("VERBOSE".to_string(), "1".to_string())]);
        // Branch filters.
        assert_eq!(cfg.jobs_for_branch("main").len(), 2);
        assert_eq!(cfg.jobs_for_branch("release/1.0").len(), 2);
        assert_eq!(cfg.jobs_for_branch("feature/x").len(), 1);
    }

    #[test]
    fn defaults_apply() {
        let cfg = parse_config("version: 1\njobs:\n  a:\n    script:\n      - echo hi\n")
            .expect("minimal config parses");
        assert!(cfg.on_push);
        assert!(!cfg.on_pull_request);
        assert_eq!(cfg.timeout_minutes, DEFAULT_TIMEOUT_MINUTES);
        assert_eq!(cfg.stages, vec!["test".to_string()]);
        assert_eq!(cfg.jobs[0].stage, "test");
        assert!(!cfg.jobs[0].allow_failure);
    }

    #[test]
    fn inline_comma_list_and_scalar_on() {
        let cfg = parse_config(
            "version: 1\non: push, pull_request\njobs:\n  a:\n    script:\n      - echo hi\n    branches: main, dev\n",
        )
        .expect("inline lists parse");
        assert!(cfg.on_push && cfg.on_pull_request);
        assert_eq!(
            cfg.jobs[0].branches,
            Some(vec!["main".to_string(), "dev".to_string()])
        );
    }

    #[test]
    fn bracketed_inline_lists() {
        let cfg = parse_config(
            "version: 1\nstages: [check, report]\njobs:\n  a:\n    stage: check\n    script:\n      - \"true\"\n    branches: [main, \"release-*\"]\n",
        )
        .unwrap();
        assert_eq!(cfg.stages, vec!["check".to_string(), "report".to_string()]);
        assert_eq!(
            cfg.jobs[0].branches,
            Some(vec!["main".to_string(), "release-*".to_string()])
        );
    }

    #[test]
    fn comments_and_quoted_hash() {
        let cfg = parse_config(
            "version: 1 # the only version\n# a full-line comment\njobs:\n  a:\n    script:\n      - echo \"# not a comment\"\n",
        )
        .expect("comments parse");
        assert_eq!(cfg.jobs[0].script, vec!["echo \"# not a comment\"".to_string()]);
    }

    #[test]
    fn errors_carry_line_numbers() {
        let err = parse_config("version: 1\njobs:\n\ta:\n").unwrap_err();
        assert_eq!(err.line, 3);
        assert!(err.message.contains("tabs"), "{}", err.message);

        let err = parse_config("version: 2\njobs:\n  a:\n    script:\n      - x\n").unwrap_err();
        assert_eq!(err.line, 1);

        let err = parse_config("version: 1\nbogus: 1\njobs:\n  a:\n    script:\n      - x\n")
            .unwrap_err();
        assert_eq!(err.line, 2);
        assert!(err.message.contains("bogus"), "{}", err.message);

        let err = parse_config("version: 1\njobs:\n  a:\n    stage: build\n").unwrap_err();
        assert!(err.message.contains("script"), "{}", err.message);

        // Bracketed inline lists are supported (e.g. for script).
        let ok = parse_config("version: 1\njobs:\n  a:\n    script: [echo, hi]\n").unwrap();
        assert_eq!(ok.jobs[0].script.len(), 2);

        let err = parse_config("version: 1\njobs:\n  a:\n    script: {x: y}\n").unwrap_err();
        assert!(err.message.contains("flow"), "{}", err.message);

        let err = parse_config("version: 1\njobs:\n   a:\n    script:\n      - x\n").unwrap_err();
        assert!(err.message.contains("multiple of 2"), "{}", err.message);
    }

    #[test]
    fn stage_must_be_declared() {
        let err = parse_config(
            "version: 1\nstages:\n  - build\njobs:\n  a:\n    stage: test\n    script:\n      - x\n",
        )
        .unwrap_err();
        assert!(err.message.contains("not in the declared stages"), "{}", err.message);
    }

    #[test]
    fn branch_pattern_matching() {
        assert!(branch_matches("*", "anything"));
        assert!(branch_matches("main", "main"));
        assert!(!branch_matches("main", "main2"));
        assert!(branch_matches("release/*", "release/1.2"));
        assert!(!branch_matches("release/*", "release"));
        assert!(branch_matches("ai/*", "ai/issue-3"));
    }

    #[test]
    fn tag_event_and_patterns() {
        let cfg = parse_config(
            "version: 1\non: [tag]\ntags: [\"v*\", \"release/*\"]\njobs:\n  a:\n    script:\n      - x\n",
        )
        .expect("tag config parses");
        assert!(!cfg.on_push && !cfg.on_pull_request && cfg.on_tag);
        assert!(cfg.tag_applies("v1.2.0"));
        assert!(cfg.tag_applies("release/3"));
        assert!(!cfg.tag_applies("nightly"));
        // No patterns: every tag applies.
        let cfg = parse_config(
            "version: 1\non:\n  - push\n  - tag\njobs:\n  a:\n    script:\n      - x\n",
        )
        .unwrap();
        assert!(cfg.tag_applies("anything"));
        // Unknown events still fail, with the tag event named.
        let err = parse_config("version: 1\non: [merge]\njobs:\n  a:\n    script:\n      - x\n")
            .unwrap_err();
        assert!(err.message.contains("tag"), "{}", err.message);
    }

    #[test]
    fn block_scalar_script_is_one_entry() {
        let cfg = parse_config(
            "version: 1\njobs:\n  a:\n    script: |\n      export X=1\n      echo $X\n",
        )
        .expect("block scalar parses");
        assert_eq!(cfg.jobs[0].script.len(), 1);
        assert_eq!(cfg.jobs[0].script[0], "export X=1\necho $X");
        // Indentation deeper than the first content line survives.
        let cfg = parse_config(
            "version: 1\njobs:\n  a:\n    script: |\n      python3 - <<'PY'\n        print(1)\n      PY\n",
        )
        .unwrap();
        assert!(cfg.jobs[0].script[0].contains("\n  print(1)\n"), "{:?}", cfg.jobs[0].script);
        // Folded form joins the lines with spaces.
        let cfg = parse_config(
            "version: 1\njobs:\n  a:\n    script: >\n      echo one\n      two\n",
        )
        .unwrap();
        assert_eq!(cfg.jobs[0].script, vec!["echo one two".to_string()]);
        // An indicator with trailing text is an error, not a scalar.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script: | now\n      echo hi\n",
        )
        .unwrap_err();
        assert!(err.message.contains("block scalar"), "{}", err.message);
    }

    #[test]
    fn after_script_and_artifacts_parse() {
        let cfg = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - make\n    after_script:\n      - make clean\n    artifacts:\n      paths: [dist/*.zip, \"reports/**\"]\n      expire_in: 14\n",
        )
        .expect("artifacts config parses");
        assert_eq!(cfg.jobs[0].after_script, vec!["make clean".to_string()]);
        let arts = cfg.jobs[0].artifacts.clone().expect("artifacts present");
        assert_eq!(arts.paths, vec!["dist/*.zip".to_string(), "reports/**".to_string()]);
        assert_eq!(arts.expire_in_days, Some(14));
        // Escaping the checkout is rejected.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    artifacts:\n      paths: [\"../secret\"]\n",
        )
        .unwrap_err();
        assert!(err.message.contains("relative"), "{}", err.message);
        // Unknown artifacts keys are rejected.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    artifacts:\n      paths: [dist]\n      when: always\n",
        )
        .unwrap_err();
        assert!(err.message.contains("when"), "{}", err.message);
    }

    #[test]
    fn downloads_parse_and_validate() {
        // A job names the sibling jobs
        // whose artifacts it receives.
        let cfg = parse_config(
            "version: 1\njobs:\n  build:\n    script:\n      - make\n  test:\n    script:\n      - make test\n    downloads: [build]\n  lint:\n    script:\n      - make lint\n    downloads: build\n",
        )
        .expect("downloads config parses");
        assert_eq!(cfg.jobs[0].downloads, Vec::<String>::new());
        assert_eq!(cfg.jobs[1].downloads, vec!["build".to_string()]);
        assert_eq!(cfg.jobs[2].downloads, vec!["build".to_string()]);
        // Unknown job names are a config error.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    downloads: [ghost]\n",
        )
        .unwrap_err();
        assert!(err.message.contains("unknown job"), "{}", err.message);
        // A job cannot download its own artifacts.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    downloads: [a]\n",
        )
        .unwrap_err();
        assert!(err.message.contains("itself"), "{}", err.message);
        // Duplicates are rejected.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n  b:\n    script:\n      - y\n    downloads: [a, a]\n",
        )
        .unwrap_err();
        assert!(err.message.contains("duplicate"), "{}", err.message);
    }

    #[test]
    fn limits_are_enforced() {
        // 21 jobs exceeds the cap.
        let mut text = String::from("version: 1\njobs:\n");
        for i in 0..21 {
            text.push_str(&format!("  j{i}:\n    script:\n      - x\n"));
        }
        let err = parse_config(&text).unwrap_err();
        assert!(err.message.contains("20"), "{}", err.message);
        // Timeout above the cap.
        let err = parse_config("version: 1\ntimeout: 121\njobs:\n  a:\n    script:\n      - x\n")
            .unwrap_err();
        assert!(err.message.contains("120"), "{}", err.message);
    }
}
