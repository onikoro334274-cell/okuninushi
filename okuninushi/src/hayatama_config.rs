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
/// (4), job sub-map / list items (6), the fields of a `services:`
/// entry (8), and a service's `env` entries (10).
const MAX_INDENT: usize = 10;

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
/// Matrix limits (DESIGN.md 5.44): at most 4 keys, 8 values per
/// key and 32 combinations per job, so one job can never fan out
/// without bound.
pub const MAX_MATRIX_KEYS: usize = 4;
pub const MAX_MATRIX_VALUES: usize = 8;
pub const MAX_MATRIX_COMBOS: usize = 32;
/// Total job rows one pipeline may create after matrix expansion.
pub const MAX_EXPANDED_JOBS: usize = 64;
pub const MAX_DEPENDS_ON: usize = 10;
pub const MAX_RETRY: i64 = 5;
pub const MAX_SERVICES: usize = 5;
pub const MAX_CACHE_PATHS: usize = 20;
/// Isolation limits (DESIGN.md 5.45): the image name follows the
/// Torifune image-name rules; cpu is a core count and pids a plain
/// process count, both capped well above any sane CI job.
pub const MAX_IMAGE_NAME_LEN: usize = 128;
pub const MAX_LIMIT_CPU: f64 = 1024.0;
pub const MAX_LIMIT_PIDS: i64 = 1_000_000;

/// Artifact declaration of one job: paths (relative to
/// the checkout, glob patterns allowed) the runner uploads when the
/// job ends, and an optional expiry in days.
#[derive(Debug, Clone, PartialEq)]
pub struct CiArtifactsDef {
    pub paths: Vec<String>,
    pub expire_in_days: Option<i64>,
}

/// The status gate of a job's `when:` (DESIGN.md 5.44). `Success`
/// is the historical behaviour: the job runs when everything
/// before it succeeded. `Always` runs once everything before it is
/// finished, whatever the outcome. `Failure` runs only when
/// something before it failed (cleanup / notification jobs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhenStatus {
    Success,
    Always,
    Failure,
}

impl WhenStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            WhenStatus::Success => "success",
            WhenStatus::Always => "always",
            WhenStatus::Failure => "failure",
        }
    }

    pub fn parse(s: &str) -> Option<WhenStatus> {
        match s {
            "success" => Some(WhenStatus::Success),
            "always" => Some(WhenStatus::Always),
            "failure" => Some(WhenStatus::Failure),
            _ => None,
        }
    }
}

/// A job's `when:` conditions (DESIGN.md 5.44). Every present
/// condition must hold for the job to be part of a pipeline; the
/// status gate is evaluated later, at claim/recompute time.
#[derive(Debug, Clone, PartialEq)]
pub struct CiWhen {
    /// Pipeline events the job runs for (push / pull_request /
    /// manual / tag / schedule).
    pub events: Option<Vec<String>>,
    /// Branch patterns, same syntax as the job-level `branches`.
    pub branches: Option<Vec<String>>,
    /// Tag patterns (only meaningful for tag pipelines).
    pub tags: Option<Vec<String>>,
    /// Changed-path globs (see `path_matches`).
    pub paths: Option<Vec<String>>,
    pub status: WhenStatus,
}

impl Default for CiWhen {
    fn default() -> Self {
        CiWhen {
            events: None,
            branches: None,
            tags: None,
            paths: None,
            status: WhenStatus::Success,
        }
    }
}

/// A job's `cache:` declaration (DESIGN.md 5.44): the runner keeps
/// the listed checkout-relative paths in a per-repository cache
/// directory on the runner host, keyed by `key` (which may embed
/// `{branch}` and `{sha}` placeholders). `restore_keys` are key
/// prefixes tried, in order, when the exact key is missing.
#[derive(Debug, Clone, PartialEq)]
pub struct CiCacheDef {
    pub key: String,
    pub restore_keys: Vec<String>,
    pub paths: Vec<String>,
}

/// A job's `services:` entry (DESIGN.md 5.44): a helper process
/// the runner starts next to the job (process model — no
/// containers), waits for `port` to accept a connection when one
/// is given, and stops when the job ends.
#[derive(Debug, Clone, PartialEq)]
pub struct CiServiceDef {
    pub name: String,
    pub command: String,
    pub env: Vec<(String, String)>,
    pub port: Option<i64>,
    pub wait_secs: i64,
}

/// A job's isolation declaration (DESIGN.md 5.45): run the job's
/// steps inside a Torifune container instead of directly on the
/// runner host. `image` names a rootfs the runner host prepared
/// beforehand (`torifune import`); the limits are optional and map
/// onto Torifune's cgroup limits. Present only when the job writes
/// `isolation: torifune` — absence is the historical shell
/// execution, unchanged.
#[derive(Debug, Clone, PartialEq)]
pub struct CiIsolationDef {
    pub image: String,
    /// Memory limit in bytes (`memory.max`).
    pub memory_bytes: Option<u64>,
    /// CPU quota in cores (1.0 = one full core).
    pub cpu: Option<f64>,
    /// Process-count limit (`pids.max`).
    pub pids: Option<i64>,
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
    /// Names of jobs that must finish before this job may start
    /// (DESIGN.md 5.44). Naming a matrix job depends on all of its
    /// instances.
    pub depends_on: Vec<String>,
    pub when: CiWhen,
    /// Matrix dimensions in declaration order: key -> values. The
    /// job expands to one pipeline job per combination.
    pub matrix: Vec<(String, Vec<String>)>,
    /// Extra attempts of the script after a failure (0 = the
    /// historical single attempt).
    pub retry: i64,
    pub cache: Option<CiCacheDef>,
    pub services: Vec<CiServiceDef>,
    /// Step isolation (DESIGN.md 5.45): `isolation: torifune`
    /// plus its `image` / `limits`. None = run on the runner host.
    pub isolation: Option<CiIsolationDef>,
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

    /// The context a job selection runs against (DESIGN.md 5.44):
    /// the pipeline's event, the branch (or tag) it targets, and
    /// the paths the head commit changed.
    pub fn select_jobs(&self, event: &str, branch: &str, changed_paths: &[String]) -> Vec<ExpandedJob> {
        let mut out = Vec::new();
        for (idx, job) in self.jobs.iter().enumerate() {
            if !Self::job_selected(job, event, branch, changed_paths) {
                continue;
            }
            out.extend(expand_job(job, idx));
        }
        out
    }

    /// Branch filters (legacy keys and `when.branches`), the
    /// `when` event/tag/path conditions. Tag pipelines historically
    /// ignore the branch-oriented filters — the config-level
    /// `tags:` glob already selected them — but `when.events`,
    /// `when.tags` and `when.paths` still apply there.
    fn job_selected(job: &CiJobDef, event: &str, branch: &str, changed_paths: &[String]) -> bool {
        if event != "tag" {
            if !Self::job_applies(job, branch) {
                return false;
            }
            if let Some(branches) = &job.when.branches {
                if !branches.iter().any(|p| branch_matches(p, branch)) {
                    return false;
                }
            }
        } else if let Some(tags) = &job.when.tags {
            if !tags.iter().any(|p| branch_matches(p, branch)) {
                return false;
            }
        }
        if let Some(events) = &job.when.events {
            if !events.iter().any(|e| e == event) {
                return false;
            }
        }
        if let Some(paths) = &job.when.paths {
            if !changed_paths
                .iter()
                .any(|cp| paths.iter().any(|p| path_matches(p, cp)))
            {
                return false;
            }
        }
        true
    }
}

/// One concrete pipeline job after matrix expansion: the job
/// definition plus, for matrix jobs, the display name (with the
/// combination appended) and the combination's values (which the
/// runner receives as environment variables).
#[derive(Debug, Clone, PartialEq)]
pub struct ExpandedJob {
    /// Index into `CiConfig.jobs`.
    pub def_index: usize,
    pub name: String,
    pub matrix: Vec<(String, String)>,
}

/// Expand one job definition into its matrix instances (a single
/// instance with an empty combination when the job declares no
/// matrix). `def_index` is the definition's position in
/// `CiConfig.jobs`.
pub fn expand_job(job: &CiJobDef, def_index: usize) -> Vec<ExpandedJob> {
    if job.matrix.is_empty() {
        return vec![ExpandedJob {
            def_index,
            name: job.name.clone(),
            matrix: Vec::new(),
        }];
    }
    let mut combos: Vec<Vec<(String, String)>> = vec![Vec::new()];
    for (key, values) in &job.matrix {
        let mut next = Vec::new();
        for combo in &combos {
            for v in values {
                let mut c = combo.clone();
                c.push((key.clone(), v.clone()));
                next.push(c);
            }
        }
        combos = next;
    }
    combos
        .into_iter()
        .map(|combo| {
            let suffix = combo
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
            ExpandedJob {
                def_index,
                name: format!("{} ({suffix})", job.name),
                matrix: combo,
            }
        })
        .collect()
}

/// Changed-path glob for `when.paths` (DESIGN.md 5.44): `*`
/// matches any run of characters except `/`, `**` matches any run
/// including `/`, a trailing `/` matches everything under that
/// directory, and anything else must match exactly.
pub fn path_matches(pattern: &str, path: &str) -> bool {
    if let Some(dir) = pattern.strip_suffix('/') {
        return path.starts_with(&format!("{dir}/")) || path == dir;
    }
    glob_match(pattern.as_bytes(), path.as_bytes())
}

fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    if pat.is_empty() {
        return text.is_empty();
    }
    if pat.starts_with(b"**") {
        // `**` (optionally followed by `/`) matches across `/`.
        let rest = if pat.len() > 2 && pat[2] == b'/' { &pat[3..] } else { &pat[2..] };
        for skip in 0..=text.len() {
            if glob_match(rest, &text[skip..]) {
                return true;
            }
        }
        return false;
    }
    if pat[0] == b'*' {
        let rest = &pat[1..];
        let mut i = 0;
        loop {
            if glob_match(rest, &text[i..]) {
                return true;
            }
            if i >= text.len() || text[i] == b'/' {
                return false;
            }
            i += 1;
        }
    }
    if text.is_empty() || pat[0] != text[0] {
        return false;
    }
    glob_match(&pat[1..], &text[1..])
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
        "depends_on",
        "when",
        "matrix",
        "retry",
        "cache",
        "services",
        "isolation",
        "image",
        "limits",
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
        // depends_on: names of jobs that must finish first. The
        // names are resolved (existence, stage order, cycles)
        // after every job has been parsed.
        let mut depends_on: Vec<String> = Vec::new();
        if let Some(n) = map_get(fields, "depends_on") {
            for (d, l) in scalar_list(n, "depends_on")? {
                if d.is_empty() {
                    return Err(CiConfigError::new(
                        l,
                        format!("job '{name}': depends_on entries must not be empty"),
                    ));
                }
                if depends_on.contains(&d) {
                    return Err(CiConfigError::new(
                        l,
                        format!("job '{name}': duplicate depends_on entry '{d}'"),
                    ));
                }
                depends_on.push(d);
            }
            if depends_on.len() > MAX_DEPENDS_ON {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{name}': depends_on must have at most {MAX_DEPENDS_ON} entries"),
                ));
            }
        }
        let when = match map_get(fields, "when") {
            Some(n) => parse_when(n, name)?,
            None => CiWhen::default(),
        };
        let matrix = match map_get(fields, "matrix") {
            Some(n) => parse_matrix(n, name)?,
            None => Vec::new(),
        };
        let retry = match map_get(fields, "retry") {
            Some(n) => match as_scalar(n, "retry")? {
                Scalar::Int(v) if (0..=MAX_RETRY).contains(v) => *v,
                Scalar::Int(v) => {
                    return Err(CiConfigError::new(
                        n.line(),
                        format!("job '{name}': retry must be between 0 and {MAX_RETRY} (got {v})"),
                    ))
                }
                _ => {
                    return Err(CiConfigError::new(
                        n.line(),
                        format!("job '{name}': retry must be an integer"),
                    ))
                }
            },
            None => 0,
        };
        let cache = match map_get(fields, "cache") {
            Some(n) => Some(parse_cache(n, name)?),
            None => None,
        };
        let services = match map_get(fields, "services") {
            Some(n) => parse_services(n, name)?,
            None => Vec::new(),
        };
        let isolation = parse_isolation(fields, name)?;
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
            depends_on,
            when,
            matrix,
            retry,
            cache,
            services,
            isolation,
            stage_index: 0,
        });
    }

    // downloads references resolve against the full job set: an
    // entry must name another job of this pipeline (a job cannot
    // download its own artifacts). Whether the named job actually
    // produced artifacts is a runtime question (see ci-guide.md).
    // Matrix jobs take no part in downloads on either side: an
    // instance's artifacts would be ambiguous across combinations.
    for j in &jobs {
        if !j.matrix.is_empty() && !j.downloads.is_empty() {
            return Err(CiConfigError::new(
                jobs_node.line(),
                format!("job '{}': downloads cannot be combined with matrix", j.name),
            ));
        }
        for d in &j.downloads {
            if *d == j.name {
                return Err(CiConfigError::new(
                    jobs_node.line(),
                    format!("job '{}': downloads cannot name the job itself", j.name),
                ));
            }
            match jobs.iter().find(|o| o.name == *d) {
                None => {
                    return Err(CiConfigError::new(
                        jobs_node.line(),
                        format!("job '{}': downloads names unknown job '{d}'", j.name),
                    ));
                }
                Some(target) if !target.matrix.is_empty() => {
                    return Err(CiConfigError::new(
                        jobs_node.line(),
                        format!(
                            "job '{}': downloads cannot name matrix job '{d}' \
                             (its artifacts differ per combination)",
                            j.name
                        ),
                    ));
                }
                _ => {}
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

    // depends_on resolution (DESIGN.md 5.44): every entry must
    // name another job, in the same or an earlier stage, and the
    // same-stage subgraph must be acyclic (across stages the stage
    // order already forbids cycles).
    for j in &jobs {
        for d in &j.depends_on {
            if *d == j.name {
                return Err(CiConfigError::new(
                    jobs_node.line(),
                    format!("job '{}': depends_on cannot name the job itself", j.name),
                ));
            }
            match jobs.iter().find(|o| o.name == *d) {
                None => {
                    return Err(CiConfigError::new(
                        jobs_node.line(),
                        format!("job '{}': depends_on names unknown job '{d}'", j.name),
                    ));
                }
                Some(target) if target.stage_index > j.stage_index => {
                    return Err(CiConfigError::new(
                        jobs_node.line(),
                        format!(
                            "job '{}': depends_on '{d}' is in a later stage \
                             ('{}' after '{}'); dependencies must be in the \
                             same or an earlier stage",
                            j.name, target.stage, j.stage
                        ),
                    ));
                }
                _ => {}
            }
        }
    }
    {
        // Cycle check over the full dependency graph (iterative
        // DFS with a visiting stack).
        let index_of = |name: &str| jobs.iter().position(|o| o.name == name).unwrap_or(usize::MAX);
        let mut state = vec![0u8; jobs.len()]; // 0=unseen 1=in-stack 2=done
        for start in 0..jobs.len() {
            if state[start] != 0 {
                continue;
            }
            let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
            state[start] = 1;
            while let Some(&mut (node, ref mut child)) = stack.last_mut() {
                if *child < jobs[node].depends_on.len() {
                    let dep = jobs[node].depends_on[*child].clone();
                    *child += 1;
                    let di = index_of(&dep);
                    if di == usize::MAX {
                        continue;
                    }
                    if state[di] == 1 {
                        return Err(CiConfigError::new(
                            jobs_node.line(),
                            format!(
                                "job '{}': depends_on forms a cycle (via '{dep}')",
                                jobs[node].name
                            ),
                        ));
                    }
                    if state[di] == 0 {
                        state[di] = 1;
                        stack.push((di, 0));
                    }
                } else {
                    state[node] = 2;
                    stack.pop();
                }
            }
        }
    }
    // The matrix expansion of the whole file stays bounded.
    let expanded_total: usize = jobs
        .iter()
        .map(|j| {
            j.matrix
                .iter()
                .fold(1usize, |acc, (_, values)| acc * values.len())
        })
        .sum();
    if expanded_total > MAX_EXPANDED_JOBS {
        return Err(CiConfigError::new(
            jobs_node.line(),
            format!(
                "the jobs expand to {expanded_total} pipeline jobs \
                 (max {MAX_EXPANDED_JOBS}); reduce the matrix sizes"
            ),
        ));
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

/// A valid environment-variable name (matrix keys become env
/// vars, so they follow the shell's rules).
fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    name.len() <= 64 && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Checkout-relative paths (cache paths share the artifacts
/// rules): non-empty, relative, no `..` segments.
fn check_rel_paths(
    node: &Node,
    job: &str,
    what: &str,
) -> Result<Vec<String>, CiConfigError> {
    let mut paths = Vec::new();
    for (p, l) in scalar_list(node, what)? {
        if p.is_empty() || p.starts_with('/') || p.split('/').any(|seg| seg == "..") {
            return Err(CiConfigError::new(
                l,
                format!("job '{job}': {what} must be relative and stay inside the checkout (got '{p}')"),
            ));
        }
        paths.push(p);
    }
    Ok(paths)
}

/// Parse a job's `when:` map (DESIGN.md 5.44): `events`,
/// `branches`, `tags`, `paths` lists and the `status` gate.
fn parse_when(node: &Node, job: &str) -> Result<CiWhen, CiConfigError> {
    let Node::Map(entries, _) = node else {
        return Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': when must be a map (events / branches / tags / paths / status)"),
        ));
    };
    const WHEN_KEYS: &[&str] = &["events", "branches", "tags", "paths", "status"];
    for (k, _, l) in entries {
        if !WHEN_KEYS.contains(&k.as_str()) {
            return Err(CiConfigError::new(
                *l,
                format!("unknown key '{k}' in when of job '{job}' (events / branches / tags / paths / status)"),
            ));
        }
    }
    let mut when = CiWhen::default();
    if let Some(n) = map_get(entries, "events") {
        let mut events = Vec::new();
        for (e, l) in scalar_list(n, "when.events")? {
            match e.as_str() {
                "push" | "pull_request" | "manual" | "tag" | "schedule" => events.push(e),
                other => {
                    return Err(CiConfigError::new(
                        l,
                        format!(
                            "job '{job}': unknown event '{other}' in when.events \
                             (push / pull_request / manual / tag / schedule)"
                        ),
                    ))
                }
            }
        }
        when.events = Some(events);
    }
    for (key, slot) in [
        ("branches", &mut when.branches),
        ("tags", &mut when.tags),
    ] {
        if let Some(n) = map_get(entries, key) {
            let mut pats = Vec::new();
            for (p, l) in scalar_list(n, "when list")? {
                if p.is_empty() {
                    return Err(CiConfigError::new(
                        l,
                        format!("job '{job}': when.{key} patterns must not be empty"),
                    ));
                }
                pats.push(p);
            }
            *slot = Some(pats);
        }
    }
    if let Some(n) = map_get(entries, "paths") {
        let paths = check_rel_paths(n, job, "when.paths")?;
        if paths.is_empty() {
            return Err(CiConfigError::new(
                n.line(),
                format!("job '{job}': when.paths must not be empty"),
            ));
        }
        when.paths = Some(paths);
    }
    if let Some(n) = map_get(entries, "status") {
        match as_scalar(n, "when.status")? {
            Scalar::Str(s) => {
                when.status = WhenStatus::parse(s).ok_or_else(|| {
                    CiConfigError::new(
                        n.line(),
                        format!(
                            "job '{job}': when.status must be success, always or failure (got '{s}')"
                        ),
                    )
                })?;
            }
            _ => {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{job}': when.status must be success, always or failure"),
                ))
            }
        }
    }
    Ok(when)
}

/// Parse a job's `matrix:` map: dimension name -> value list.
/// Keys become environment variables for the instance, so they
/// must be valid env names.
fn parse_matrix(node: &Node, job: &str) -> Result<Vec<(String, Vec<String>)>, CiConfigError> {
    let Node::Map(entries, _) = node else {
        return Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': matrix must be a map of dimension -> values"),
        ));
    };
    if entries.is_empty() || entries.len() > MAX_MATRIX_KEYS {
        return Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': matrix must have between 1 and {MAX_MATRIX_KEYS} dimensions"),
        ));
    }
    let mut matrix: Vec<(String, Vec<String>)> = Vec::new();
    let mut combos = 1usize;
    for (key, vnode, l) in entries {
        if !valid_env_name(key) {
            return Err(CiConfigError::new(
                *l,
                format!(
                    "job '{job}': matrix key '{key}' is not a valid environment variable name"
                ),
            ));
        }
        let mut values = Vec::new();
        for (v, vl) in scalar_list(vnode, "matrix values")? {
            if v.is_empty() {
                return Err(CiConfigError::new(
                    vl,
                    format!("job '{job}': matrix values must not be empty"),
                ));
            }
            if values.contains(&v) {
                return Err(CiConfigError::new(
                    vl,
                    format!("job '{job}': duplicate matrix value '{v}' for '{key}'"),
                ));
            }
            values.push(v);
        }
        if values.is_empty() || values.len() > MAX_MATRIX_VALUES {
            return Err(CiConfigError::new(
                vnode.line(),
                format!(
                    "job '{job}': matrix dimension '{key}' must have between 1 and {MAX_MATRIX_VALUES} values"
                ),
            ));
        }
        combos *= values.len();
        matrix.push((key.clone(), values));
    }
    if combos > MAX_MATRIX_COMBOS {
        return Err(CiConfigError::new(
            node.line(),
            format!(
                "job '{job}': matrix expands to {combos} combinations (max {MAX_MATRIX_COMBOS})"
            ),
        ));
    }
    Ok(matrix)
}

/// Parse a job's `cache:` map: `key` (required), `restore_keys`
/// and `paths` (required, checkout-relative).
fn parse_cache(node: &Node, job: &str) -> Result<CiCacheDef, CiConfigError> {
    let Node::Map(entries, _) = node else {
        return Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': cache must be a map with 'key', 'paths' and optional 'restore_keys'"),
        ));
    };
    for (k, _, l) in entries {
        if k != "key" && k != "restore_keys" && k != "paths" {
            return Err(CiConfigError::new(
                *l,
                format!("unknown key '{k}' in cache of job '{job}' (key / restore_keys / paths)"),
            ));
        }
    }
    let key_node = map_get(entries, "key").ok_or_else(|| {
        CiConfigError::new(node.line(), format!("job '{job}': cache.key is required"))
    })?;
    let key = match as_scalar(key_node, "cache.key")? {
        Scalar::Str(s) if !s.trim().is_empty() && s.len() <= 200 => s.clone(),
        _ => {
            return Err(CiConfigError::new(
                key_node.line(),
                format!("job '{job}': cache.key must be a non-empty string of at most 200 characters"),
            ))
        }
    };
    let mut restore_keys = Vec::new();
    if let Some(n) = map_get(entries, "restore_keys") {
        for (rk, l) in scalar_list(n, "cache.restore_keys")? {
            if rk.is_empty() || rk.len() > 200 {
                return Err(CiConfigError::new(
                    l,
                    format!("job '{job}': cache.restore_keys entries must be 1-200 characters"),
                ));
            }
            restore_keys.push(rk);
        }
        if restore_keys.len() > 10 {
            return Err(CiConfigError::new(
                n.line(),
                format!("job '{job}': cache.restore_keys must have at most 10 entries"),
            ));
        }
    }
    let paths_node = map_get(entries, "paths").ok_or_else(|| {
        CiConfigError::new(node.line(), format!("job '{job}': cache.paths is required"))
    })?;
    let paths = check_rel_paths(paths_node, job, "cache.paths")?;
    if paths.is_empty() || paths.len() > MAX_CACHE_PATHS {
        return Err(CiConfigError::new(
            paths_node.line(),
            format!("job '{job}': cache.paths must have between 1 and {MAX_CACHE_PATHS} entries"),
        ));
    }
    Ok(CiCacheDef { key, restore_keys, paths })
}

/// Parse a job's `services:` map: service name -> {command
/// (required), env, port, wait}. The command is a single shell
/// string (a block scalar gives a multi-line start script).
fn parse_services(node: &Node, job: &str) -> Result<Vec<CiServiceDef>, CiConfigError> {
    let Node::Map(entries, _) = node else {
        return Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': services must be a map of name -> settings"),
        ));
    };
    if entries.is_empty() || entries.len() > MAX_SERVICES {
        return Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': services must have between 1 and {MAX_SERVICES} entries"),
        ));
    }
    let mut services = Vec::new();
    for (name, snode, sline) in entries {
        if name.is_empty() || name.len() > 64 {
            return Err(CiConfigError::new(
                *sline,
                format!("job '{job}': service names must be 1-64 characters"),
            ));
        }
        let Node::Map(fields, _) = snode else {
            return Err(CiConfigError::new(
                *sline,
                format!("job '{job}': service '{name}' must be a map with a 'command'"),
            ));
        };
        for (k, _, l) in fields {
            if !["command", "env", "port", "wait"].contains(&k.as_str()) {
                return Err(CiConfigError::new(
                    *l,
                    format!(
                        "unknown key '{k}' in service '{name}' of job '{job}' (command / env / port / wait)"
                    ),
                ));
            }
        }
        let command_node = map_get(fields, "command").ok_or_else(|| {
            CiConfigError::new(
                *sline,
                format!("job '{job}': service '{name}' is missing required key 'command'"),
            )
        })?;
        let command = match command_node {
            Node::Scalar(s) => s.as_env_string(),
            Node::BlockScalar(text, _) => text.trim_end_matches('\n').to_string(),
            _ => {
                return Err(CiConfigError::new(
                    command_node.line(),
                    format!("job '{job}': service '{name}': command must be a string"),
                ))
            }
        };
        if command.trim().is_empty() {
            return Err(CiConfigError::new(
                command_node.line(),
                format!("job '{job}': service '{name}': command must not be empty"),
            ));
        }
        let env = match map_get(fields, "env") {
            Some(n) => flat_string_map(n, "service env")?,
            None => Vec::new(),
        };
        let port = match map_get(fields, "port") {
            Some(n) => match as_scalar(n, "port")? {
                Scalar::Int(p) if (1..=65535).contains(p) => Some(*p),
                Scalar::Int(p) => {
                    return Err(CiConfigError::new(
                        n.line(),
                        format!("job '{job}': service '{name}': port must be between 1 and 65535 (got {p})"),
                    ))
                }
                _ => {
                    return Err(CiConfigError::new(
                        n.line(),
                        format!("job '{job}': service '{name}': port must be an integer"),
                    ))
                }
            },
            None => None,
        };
        let wait_secs = match map_get(fields, "wait") {
            Some(n) => match as_scalar(n, "wait")? {
                Scalar::Int(w) if (1..=300).contains(w) => *w,
                Scalar::Int(w) => {
                    return Err(CiConfigError::new(
                        n.line(),
                        format!("job '{job}': service '{name}': wait must be between 1 and 300 seconds (got {w})"),
                    ))
                }
                _ => {
                    return Err(CiConfigError::new(
                        n.line(),
                        format!("job '{job}': service '{name}': wait must be an integer number of seconds"),
                    ))
                }
            },
            None => 30,
        };
        services.push(CiServiceDef {
            name: name.clone(),
            command,
            env,
            port,
            wait_secs,
        });
    }
    Ok(services)
}

/// Parse a memory size in the Torifune CLI's grammar: a byte count
/// with an optional K/M/G/T suffix (powers of 1024), e.g. `512M`,
/// `1G`, `536870912`. Returns the size in bytes.
fn parse_memory_size(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (num, mult) = match text.chars().last().unwrap() {
        'K' | 'k' => (&text[..text.len() - 1], 1u64 << 10),
        'M' | 'm' => (&text[..text.len() - 1], 1u64 << 20),
        'G' | 'g' => (&text[..text.len() - 1], 1u64 << 30),
        'T' | 't' => (&text[..text.len() - 1], 1u64 << 40),
        _ => (text, 1u64),
    };
    let n: u64 = num.parse().ok()?;
    n.checked_mul(mult)
}

/// The Torifune image-name rules (the runner resolves the name
/// with `torifune run <image>`): non-empty, ASCII alphanumerics
/// plus `.` `_` `-` `:`, never starting with a dot.
fn valid_image_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_IMAGE_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
        && !name.starts_with('.')
}

/// Parse a job's `isolation` / `image` / `limits` triple
/// (DESIGN.md 5.45). All three keys belong together: `image` and
/// `limits` without `isolation: torifune` are errors rather than
/// silently ignored settings — a limit that does not apply must
/// never look like it does.
fn parse_isolation(
    fields: &[(String, Node, usize)],
    job: &str,
) -> Result<Option<CiIsolationDef>, CiConfigError> {
    let isolation_node = map_get(fields, "isolation");
    let image_node = map_get(fields, "image");
    let limits_node = map_get(fields, "limits");
    let Some(iso) = isolation_node else {
        if let Some(n) = image_node {
            return Err(CiConfigError::new(
                n.line(),
                format!("job '{job}': image requires 'isolation: torifune'"),
            ));
        }
        if let Some(n) = limits_node {
            return Err(CiConfigError::new(
                n.line(),
                format!("job '{job}': limits require 'isolation: torifune'"),
            ));
        }
        return Ok(None);
    };
    match as_scalar(iso, "isolation")? {
        Scalar::Str(s) if s == "torifune" => {}
        Scalar::Str(s) => {
            return Err(CiConfigError::new(
                iso.line(),
                format!("job '{job}': unknown isolation '{s}' (only 'torifune' is available)"),
            ))
        }
        _ => {
            return Err(CiConfigError::new(
                iso.line(),
                format!("job '{job}': isolation must be a string ('torifune')"),
            ))
        }
    }
    let image_node = image_node.ok_or_else(|| {
        CiConfigError::new(
            iso.line(),
            format!("job '{job}': isolation 'torifune' requires an 'image' (a rootfs prepared on the runner host)"),
        )
    })?;
    let image = match as_scalar(image_node, "image")? {
        Scalar::Str(s) if valid_image_name(s) => s.clone(),
        Scalar::Str(s) => {
            return Err(CiConfigError::new(
                image_node.line(),
                format!("job '{job}': invalid image name '{s}' (letters, digits and . _ - : only, at most {MAX_IMAGE_NAME_LEN} characters, no leading dot)"),
            ))
        }
        _ => {
            return Err(CiConfigError::new(
                image_node.line(),
                format!("job '{job}': image must be a string"),
            ))
        }
    };
    let (memory_bytes, cpu, pids) = match limits_node {
        Some(n) => parse_limits(n, job)?,
        None => (None, None, None),
    };
    Ok(Some(CiIsolationDef {
        image,
        memory_bytes,
        cpu,
        pids,
    }))
}

/// Parse a job's `limits:` map (only meaningful next to
/// `isolation: torifune`): `memory` (bytes or a size string like
/// `512M`), `cpu` (cores, a positive number) and `pids` (a
/// positive integer). Unknown keys are errors, like everywhere
/// else in this format.
fn parse_limits(
    node: &Node,
    job: &str,
) -> Result<(Option<u64>, Option<f64>, Option<i64>), CiConfigError> {
    let Node::Map(entries, _) = node else {
        return Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': limits must be a map with 'memory', 'cpu' and/or 'pids'"),
        ));
    };
    if entries.is_empty() {
        return Err(CiConfigError::new(
            node.line(),
            format!("job '{job}': limits must not be empty"),
        ));
    }
    for (k, _, l) in entries {
        if !["memory", "cpu", "pids"].contains(&k.as_str()) {
            return Err(CiConfigError::new(
                *l,
                format!("unknown key '{k}' in limits of job '{job}' (memory / cpu / pids)"),
            ));
        }
    }
    let memory_bytes = match map_get(entries, "memory") {
        Some(n) => match as_scalar(n, "limits.memory")? {
            Scalar::Int(v) if *v > 0 => Some(*v as u64),
            Scalar::Int(v) => {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{job}': limits.memory must be positive (got {v})"),
                ))
            }
            Scalar::Str(s) => match parse_memory_size(s) {
                Some(v) if v > 0 => Some(v),
                _ => {
                    return Err(CiConfigError::new(
                        n.line(),
                        format!("job '{job}': limits.memory is not a valid size: '{s}' (bytes, or a K/M/G/T suffix like 512M)"),
                    ))
                }
            },
            _ => {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{job}': limits.memory must be a size (bytes or e.g. 512M)"),
                ))
            }
        },
        None => None,
    };
    let cpu = match map_get(entries, "cpu") {
        Some(n) => {
            let v = match as_scalar(n, "limits.cpu")? {
                Scalar::Int(v) => *v as f64,
                Scalar::Str(s) => match s.trim().parse::<f64>() {
                    Ok(v) => v,
                    Err(_) => {
                        return Err(CiConfigError::new(
                            n.line(),
                            format!("job '{job}': limits.cpu is not a number: '{s}'"),
                        ))
                    }
                },
                _ => {
                    return Err(CiConfigError::new(
                        n.line(),
                        format!("job '{job}': limits.cpu must be a number"),
                    ))
                }
            };
            if !v.is_finite() || v <= 0.0 || v > MAX_LIMIT_CPU {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{job}': limits.cpu must be between 0 and {MAX_LIMIT_CPU} cores (got {v})"),
                ));
            }
            Some(v)
        }
        None => None,
    };
    let pids = match map_get(entries, "pids") {
        Some(n) => match as_scalar(n, "limits.pids")? {
            Scalar::Int(v) if (1..=MAX_LIMIT_PIDS).contains(v) => Some(*v),
            Scalar::Int(v) => {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{job}': limits.pids must be between 1 and {MAX_LIMIT_PIDS} (got {v})"),
                ))
            }
            _ => {
                return Err(CiConfigError::new(
                    n.line(),
                    format!("job '{job}': limits.pids must be an integer"),
                ))
            }
        },
        None => None,
    };
    Ok((memory_bytes, cpu, pids))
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

    #[test]
    fn depends_on_parses_and_validates() {
        let cfg = parse_config(
            "version: 1\nstages: [build, test]\njobs:\n  a:\n    stage: build\n    script:\n      - x\n  b:\n    stage: test\n    script:\n      - y\n    depends_on: [a]\n",
        )
        .expect("depends_on parses");
        assert_eq!(cfg.jobs[1].depends_on, vec!["a".to_string()]);
        // Unknown target.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    depends_on: [ghost]\n",
        )
        .unwrap_err();
        assert!(err.message.contains("unknown job"), "{}", err.message);
        // Self-dependency.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    depends_on: [a]\n",
        )
        .unwrap_err();
        assert!(err.message.contains("itself"), "{}", err.message);
        // A later-stage target is rejected.
        let err = parse_config(
            "version: 1\nstages: [build, test]\njobs:\n  a:\n    stage: build\n    script:\n      - x\n    depends_on: [b]\n  b:\n    stage: test\n    script:\n      - y\n",
        )
        .unwrap_err();
        assert!(err.message.contains("later stage"), "{}", err.message);
        // Same-stage cycle.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    depends_on: [b]\n  b:\n    script:\n      - y\n    depends_on: [a]\n",
        )
        .unwrap_err();
        assert!(err.message.contains("cycle"), "{}", err.message);
    }

    #[test]
    fn when_conditions_parse_and_select() {
        let cfg = parse_config(
            "version: 1\njobs:\n  docs:\n    script:\n      - x\n    when:\n      paths: [\"docs/**\", \"*.md\"]\n  rel:\n    script:\n      - y\n    when:\n      events: [push]\n      branches: [\"release/*\"]\n  cleanup:\n    script:\n      - z\n    when:\n      status: failure\n",
        )
        .expect("when parses");
        assert_eq!(cfg.jobs[2].when.status, WhenStatus::Failure);
        // Path selection: only the docs job matches a docs change.
        let sel = cfg.select_jobs("push", "main", &["docs/guide.md".to_string()]);
        let names: Vec<&str> = sel.iter().map(|j| cfg.jobs[j.def_index].name.as_str()).collect();
        assert!(names.contains(&"docs"), "{names:?}");
        assert!(!names.contains(&"rel"), "{names:?}");
        // No path match: the docs job drops out.
        let sel = cfg.select_jobs("push", "main", &["src/main.rs".to_string()]);
        assert!(sel.iter().all(|j| cfg.jobs[j.def_index].name != "docs"));
        // Event + branch selection for the release job.
        let sel = cfg.select_jobs("push", "release/1.0", &[]);
        assert!(sel.iter().any(|j| cfg.jobs[j.def_index].name == "rel"));
        let sel = cfg.select_jobs("pull_request", "release/1.0", &[]);
        assert!(sel.iter().all(|j| cfg.jobs[j.def_index].name != "rel"));
        // Unknown when key / status are errors.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    when:\n      bogus: 1\n",
        )
        .unwrap_err();
        assert!(err.message.contains("bogus"), "{}", err.message);
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    when:\n      status: sometimes\n",
        )
        .unwrap_err();
        assert!(err.message.contains("when.status"), "{}", err.message);
    }

    #[test]
    fn path_glob_matching() {
        assert!(path_matches("src/**", "src/main.rs"));
        assert!(path_matches("src/**", "src/deep/nested/file.rs"));
        assert!(!path_matches("src/**", "srcs/main.rs"));
        assert!(path_matches("*.md", "README.md"));
        assert!(!path_matches("*.md", "docs/README.md"));
        assert!(path_matches("docs/*.md", "docs/a.md"));
        assert!(!path_matches("docs/*.md", "docs/sub/a.md"));
        assert!(path_matches("docs/", "docs/a.md"));
        assert!(path_matches("Cargo.toml", "Cargo.toml"));
        assert!(!path_matches("Cargo.toml", "sub/Cargo.toml"));
        assert!(path_matches("**/*.rs", "a/b.rs"));
        assert!(path_matches("**/*.rs", "b.rs"));
    }

    #[test]
    fn matrix_expands_with_cap() {
        let cfg = parse_config(
            "version: 1\njobs:\n  build:\n    script:\n      - make\n    matrix:\n      os: [linux, windows]\n      ver: [\"1\", \"2\"]\n",
        )
        .expect("matrix parses");
        let sel = cfg.select_jobs("push", "main", &[]);
        assert_eq!(sel.len(), 4);
        assert_eq!(sel[0].name, "build (os=linux, ver=1)");
        assert_eq!(sel[3].name, "build (os=windows, ver=2)");
        assert_eq!(
            sel[1].matrix,
            vec![
                ("os".to_string(), "linux".to_string()),
                ("ver".to_string(), "2".to_string())
            ]
        );
        // 5x8 = 40 combinations exceed the per-job cap.
        let mut text = String::from(
            "version: 1\njobs:\n  b:\n    script:\n      - x\n    matrix:\n      a: [1, 2, 3, 4, 5]\n      b: [1, 2, 3, 4, 5, 6, 7, 8]\n",
        );
        let err = parse_config(&text).unwrap_err();
        assert!(err.message.contains("32"), "{}", err.message);
        text.clear();
        // A non-env-name dimension is rejected.
        let err = parse_config(
            "version: 1\njobs:\n  b:\n    script:\n      - x\n    matrix:\n      \"not a name\": [1]\n",
        )
        .unwrap_err();
        assert!(err.message.contains("environment variable"), "{}", err.message);
        // downloads + matrix do not combine.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n  b:\n    script:\n      - y\n    downloads: [a]\n    matrix:\n      k: [1, 2]\n",
        )
        .unwrap_err();
        assert!(err.message.contains("matrix"), "{}", err.message);
    }

    #[test]
    fn retry_cache_services_parse() {
        let cfg = parse_config(
            "version: 1\njobs:\n  test:\n    script:\n      - make test\n    retry: 2\n    cache:\n      key: \"deps-{branch}\"\n      restore_keys: [deps-]\n      paths: [target, .cargo]\n    services:\n      db:\n        command: \"python3 -m http.server 18741\"\n        port: 18741\n        wait: 10\n        env:\n          MODE: test\n",
        )
        .expect("retry/cache/services parse");
        let job = &cfg.jobs[0];
        assert_eq!(job.retry, 2);
        let cache = job.cache.clone().expect("cache present");
        assert_eq!(cache.key, "deps-{branch}");
        assert_eq!(cache.restore_keys, vec!["deps-".to_string()]);
        assert_eq!(cache.paths, vec!["target".to_string(), ".cargo".to_string()]);
        assert_eq!(job.services.len(), 1);
        assert_eq!(job.services[0].name, "db");
        assert_eq!(job.services[0].port, Some(18741));
        assert_eq!(job.services[0].wait_secs, 10);
        assert_eq!(job.services[0].env, vec![("MODE".to_string(), "test".to_string())]);
        // Out-of-range values are errors.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    retry: 9\n",
        )
        .unwrap_err();
        assert!(err.message.contains("retry"), "{}", err.message);
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    cache:\n      paths: [../outside]\n      key: k\n",
        )
        .unwrap_err();
        assert!(err.message.contains("inside the checkout"), "{}", err.message);
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    services:\n      db:\n        port: 5432\n",
        )
        .unwrap_err();
        assert!(err.message.contains("command"), "{}", err.message);
    }

    #[test]
    fn legacy_configs_still_parse_unchanged() {
        // A config using none of the new keys keeps the defaults:
        // no deps, success gate, no matrix, no retry/cache/services.
        let cfg = parse_config(SAMPLE).expect("sample still parses");
        for job in &cfg.jobs {
            assert!(job.depends_on.is_empty());
            assert_eq!(job.when.status, WhenStatus::Success);
            assert!(job.matrix.is_empty());
            assert_eq!(job.retry, 0);
            assert!(job.cache.is_none());
            assert!(job.services.is_empty());
            assert!(job.isolation.is_none());
        }
        let sel = cfg.select_jobs("push", "main", &[]);
        assert_eq!(sel.len(), 2);
        assert_eq!(sel[0].name, "compile");
    }

    #[test]
    fn isolation_parse() {
        let cfg = parse_config(
            "version: 1\njobs:\n  build:\n    script:\n      - make\n    isolation: torifune\n    image: debian\n    limits:\n      memory: 512M\n      cpu: 0.5\n      pids: 256\n  plain:\n    script:\n      - echo hi\n",
        )
        .expect("isolation parse");
        let iso = cfg.jobs[0].isolation.clone().expect("isolation present");
        assert_eq!(iso.image, "debian");
        assert_eq!(iso.memory_bytes, Some(512 * 1024 * 1024));
        assert_eq!(iso.cpu, Some(0.5));
        assert_eq!(iso.pids, Some(256));
        assert!(cfg.jobs[1].isolation.is_none());
        // Byte counts and integer cpu are accepted too.
        let cfg = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n    image: img:1.0\n    limits:\n      memory: 1073741824\n      cpu: 2\n",
        )
        .expect("isolation parse (bytes/int)");
        let iso = cfg.jobs[0].isolation.clone().expect("isolation present");
        assert_eq!(iso.memory_bytes, Some(1073741824));
        assert_eq!(iso.cpu, Some(2.0));
        assert_eq!(iso.pids, None);
        // No limits at all is fine.
        let cfg = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n    image: debian\n",
        )
        .expect("isolation parse (no limits)");
        let iso = cfg.jobs[0].isolation.clone().expect("isolation present");
        assert_eq!(iso.memory_bytes, None);
        assert_eq!(iso.cpu, None);
    }

    #[test]
    fn isolation_errors() {
        // image without isolation.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    image: debian\n",
        )
        .unwrap_err();
        assert!(err.message.contains("isolation"), "{}", err.message);
        // limits without isolation.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    limits:\n      memory: 512M\n",
        )
        .unwrap_err();
        assert!(err.message.contains("isolation"), "{}", err.message);
        // isolation without an image.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n",
        )
        .unwrap_err();
        assert!(err.message.contains("image"), "{}", err.message);
        // unknown isolation mode.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: docker\n    image: debian\n",
        )
        .unwrap_err();
        assert!(err.message.contains("unknown isolation"), "{}", err.message);
        // invalid image names (path traversal, leading dot).
        for bad in ["../evil", ".hidden", "a/b", ""] {
            let err = parse_config(&format!(
                "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n    image: \"{bad}\"\n"
            ))
            .unwrap_err();
            assert!(err.message.contains("image"), "{bad}: {}", err.message);
        }
        // invalid limits values and keys.
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n    image: debian\n    limits:\n      memory: lots\n",
        )
        .unwrap_err();
        assert!(err.message.contains("memory"), "{}", err.message);
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n    image: debian\n    limits:\n      cpu: 0\n",
        )
        .unwrap_err();
        assert!(err.message.contains("cpu"), "{}", err.message);
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n    image: debian\n    limits:\n      pids: 0\n",
        )
        .unwrap_err();
        assert!(err.message.contains("pids"), "{}", err.message);
        let err = parse_config(
            "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n    image: debian\n    limits:\n      disk: 1G\n",
        )
        .unwrap_err();
        assert!(err.message.contains("unknown key"), "{}", err.message);
    }

    #[test]
    fn memory_size_grammar() {
        assert_eq!(parse_memory_size("1024"), Some(1024));
        assert_eq!(parse_memory_size("512K"), Some(512 * 1024));
        assert_eq!(parse_memory_size("512M"), Some(512 * 1024 * 1024));
        assert_eq!(parse_memory_size("2G"), Some(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_memory_size("1t"), Some(1024u64 * 1024 * 1024 * 1024));
        assert_eq!(parse_memory_size(" 256M "), Some(256 * 1024 * 1024));
        assert_eq!(parse_memory_size(""), None);
        assert_eq!(parse_memory_size("abc"), None);
        assert_eq!(parse_memory_size("-5"), None);
        assert_eq!(parse_memory_size("1.5G"), None);
    }
}
