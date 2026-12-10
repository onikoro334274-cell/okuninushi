//! Git operations via the `git` CLI (DESIGN.md section 3: no hand-rolled
//! protocol implementation; the git binary does the real work).

use std::path::{Path, PathBuf};
use std::process::Command;

fn run_git(args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git")
        .args(args)
        .output()
        .map_err(|e| format!("git spawn failed: {e}"))
}

fn run_git_ok(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = run_git(args)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Create a bare repository at `path` with the given default branch.
pub fn init_bare(path: &Path, default_branch: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let path_str = path.to_string_lossy().to_string();
    run_git_ok(&["init", "--bare", "-b", default_branch, &path_str])?;
    // Allow smart-HTTP push/pull when served through http-backend style setups.
    let _ = run_git(&["-C", &path_str, "config", "http.receivepack", "true"]);
    let _ = run_git(&["-C", &path_str, "config", "http.uploadpack", "true"]);
    Ok(())
}

/// True if the repository has at least one commit on the given ref.
pub fn ref_exists(repo: &Path, refname: &str) -> bool {
    resolve_commit(repo, refname).is_some()
}

/// Resolve a ref (branch, tag, SHA, ...) to its commit SHA.
///
/// Security: callers must pass the returned SHA — never the raw
/// refname — as a positional argument to other git commands. A branch
/// name is attacker-controlled (anyone with push access can create a
/// branch named e.g. `--output=/some/path` via receive-pack, since
/// git's refname rules allow a leading dash), and a bare refname in
/// `git log <ref>` position would be parsed as a command-line option.
/// The `{ref}^{commit}` form used here cannot be mistaken for an
/// option: an option-like refname simply fails to resolve.
pub fn resolve_commit(repo: &Path, refname: &str) -> Option<String> {
    let p = repo.to_string_lossy();
    let target = format!("{refname}^{{commit}}");
    run_git_ok(&["-C", &p, "rev-parse", "--verify", "--quiet", &target])
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn list_branches(repo: &Path) -> Vec<String> {
    let p = repo.to_string_lossy();
    match run_git_ok(&[
        "-C",
        &p,
        // Non-ASCII refnames must come back raw, never C-style
        // quoted (core.quotepath), whatever the repo config says.
        "-c",
        "core.quotepath=false",
        "for-each-ref",
        "--format=%(refname:short)",
        "refs/heads",
    ]) {
        Ok(out) => String::from_utf8_lossy(&out)
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// The branch the repository's HEAD symref points at, or None when
/// HEAD is detached or the repository cannot be read.
pub fn head_branch(repo: &Path) -> Option<String> {
    let p = repo.to_string_lossy();
    run_git_ok(&["-C", &p, "symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Point HEAD at the given branch, so clones check it out by
/// default (DESIGN.md 5.46). The target is passed as a full ref
/// (`refs/heads/<branch>`), which never starts with a dash and so
/// cannot be mistaken for a command-line option even for a branch
/// whose name begins with one. Callers validate the branch against
/// `list_branches` first.
pub fn set_head_branch(repo: &Path, branch: &str) -> Result<(), String> {
    let p = repo.to_string_lossy();
    let target = format!("refs/heads/{branch}");
    run_git_ok(&["-C", &p, "symbolic-ref", "HEAD", &target])?;
    Ok(())
}

/// Tag names in the repository (refs/tags), raw (never C-style
/// quoted), in git's own refname order. Used by the tag list page
/// and the ref switcher.
pub fn list_tags(repo: &Path) -> Vec<String> {
    let p = repo.to_string_lossy();
    match run_git_ok(&[
        "-C",
        &p,
        "-c",
        "core.quotepath=false",
        "for-each-ref",
        "--format=%(refname:short)",
        "refs/tags",
    ]) {
        Ok(out) => String::from_utf8_lossy(&out)
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[derive(Debug, Clone)]
pub struct TreeEntry {
    pub mode: String,
    pub kind: String, // "tree" | "blob"
    pub name: String,
}

/// List one tree level. `path` is "" for the repository root.
pub fn list_tree(repo: &Path, refname: &str, path: &str) -> Result<Vec<TreeEntry>, String> {
    let p = repo.to_string_lossy();
    // Resolve first so an option-like refname never reaches git as an
    // argument (see resolve_commit).
    let sha = resolve_commit(repo, refname).ok_or_else(|| "unknown ref".to_string())?;
    let spec = if path.is_empty() {
        sha
    } else {
        format!("{sha}:{path}")
    };
    // `-z`: records are NUL-terminated and names are raw bytes.
    // Without it, git C-style quotes non-ASCII names
    // ("SuperCard\350\250\255...") regardless of intent, and names
    // containing spaces or tabs cannot be told apart from the
    // quoting. Parsing bytes here keeps this independent of the
    // repository's own git config.
    let out = run_git_ok(&["-C", &p, "ls-tree", "-z", &spec])?;
    let mut entries = Vec::new();
    for record in out.split(|b| *b == 0) {
        if record.is_empty() {
            continue;
        }
        // format: "<mode> <type> <sha>\t<name>"
        let tab = match record.iter().position(|b| *b == b'\t') {
            Some(t) => t,
            None => continue,
        };
        let meta = String::from_utf8_lossy(&record[..tab]);
        let mut parts = meta.split_whitespace();
        let mode = parts.next().unwrap_or("").to_string();
        let kind = parts.next().unwrap_or("").to_string();
        entries.push(TreeEntry {
            mode,
            kind,
            name: String::from_utf8_lossy(&record[tab + 1..]).into_owned(),
        });
    }
    // Directories first, then files, each alphabetical.
    entries.sort_by(|a, b| {
        let ka = if a.kind == "tree" { 0 } else { 1 };
        let kb = if b.kind == "tree" { 0 } else { 1 };
        ka.cmp(&kb).then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

/// Read a blob's raw bytes. Rejects oversized blobs (> 2 MiB).
pub fn read_blob(repo: &Path, refname: &str, path: &str) -> Result<Vec<u8>, String> {
    let p = repo.to_string_lossy();
    let sha = resolve_commit(repo, refname).ok_or_else(|| "unknown ref".to_string())?;
    let spec = format!("{sha}:{path}");
    let out = run_git_ok(&["-C", &p, "cat-file", "-p", &spec])?;
    if out.len() > 2 * 1024 * 1024 {
        return Err("file too large to display".to_string());
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct CommitInfo {
    pub sha: String,
    pub author: String,
    pub timestamp: i64,
    pub subject: String,
}

pub fn list_commits(repo: &Path, refname: &str, limit: usize) -> Result<Vec<CommitInfo>, String> {
    let p = repo.to_string_lossy();
    // Resolve first: a raw branch name in this position is parsed as
    // a git option when it starts with '-' (see resolve_commit).
    let sha = resolve_commit(repo, refname).ok_or_else(|| "unknown ref".to_string())?;
    let fmt = "--format=%H%x1f%an%x1f%at%x1f%s";
    let n = format!("-n{limit}");
    let out = run_git_ok(&["-C", &p, "log", &n, fmt, &sha])?;
    let text = String::from_utf8_lossy(&out);
    let mut commits = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\u{1f}').collect();
        if parts.len() == 4 {
            commits.push(CommitInfo {
                sha: parts[0].to_string(),
                author: parts[1].to_string(),
                timestamp: parts[2].parse().unwrap_or(0),
                subject: parts[3].to_string(),
            });
        }
    }
    Ok(commits)
}

/// Full `git show` output (message + patch) for one commit, truncated.
pub fn show_commit(repo: &Path, sha: &str) -> Result<String, String> {
    let p = repo.to_string_lossy();
    let out = run_git_ok(&[
        "-C",
        &p,
        // Diff headers inside `show` carry paths; keep them raw.
        "-c",
        "core.quotepath=false",
        "show",
        "--format=fuller",
        sha,
    ])?;
    let mut text = String::from_utf8_lossy(&out).to_string();
    const MAX: usize = 200 * 1024;
    if text.len() > MAX {
        text.truncate(MAX);
        text.push_str("\n... (truncated)\n");
    }
    Ok(text)
}

/// Current ref tips as (refname, sha) pairs, e.g. ("refs/heads/main", "abc…").
pub fn ref_tips(repo: &Path) -> Vec<(String, String)> {
    let p = repo.to_string_lossy();
    match run_git_ok(&[
        "-C",
        &p,
        "-c",
        "core.quotepath=false",
        "for-each-ref",
        "--format=%(refname) %(objectname)",
    ]) {
        Ok(out) => String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|line| {
                // Split at the LAST space: the SHA is a fixed token
                // at the end, the refname is everything before it.
                let (name, sha) = line.rsplit_once(' ')?;
                Some((name.to_string(), sha.trim().to_string()))
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Commit messages reachable from `inclusions` but not from any of
/// `exclusions`, newest first, as (sha, full message) pairs.
pub fn log_messages(
    repo: &Path,
    inclusions: &[String],
    exclusions: &[String],
    limit: usize,
) -> Vec<(String, String)> {
    if inclusions.is_empty() {
        return Vec::new();
    }
    let p = repo.to_string_lossy();
    let fmt = "--format=%H%x1f%B%x1e";
    let n = format!("-n{limit}");
    let mut args: Vec<&str> = vec!["-C", &p, "log", &n, fmt];
    args.extend(inclusions.iter().map(|s| s.as_str()));
    if !exclusions.is_empty() {
        args.push("--not");
        args.extend(exclusions.iter().map(|s| s.as_str()));
    }
    match run_git_ok(&args) {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out);
            let mut commits = Vec::new();
            for record in text.split('\u{1e}') {
                let record = record.trim_start_matches('\n');
                if record.is_empty() {
                    continue;
                }
                if let Some((sha, message)) = record.split_once('\u{1f}') {
                    commits.push((sha.to_string(), message.trim_end().to_string()));
                }
            }
            commits
        }
        Err(_) => Vec::new(),
    }
}

/// One commit from `log_commits_detailed`: the full message plus the
/// author identity and author date (YYYY-MM-DD in the commit's own
/// timezone), used by the post-push processing to record
/// commit-message time entries against the commit's author.
#[derive(Debug, Clone)]
pub struct CommitDetail {
    pub sha: String,
    pub message: String,
    pub author_name: String,
    pub author_email: String,
    pub author_date: String,
}

/// Like `log_messages`, but also returns the author name / email /
/// author date of each commit. The author fields sit *before* the
/// free-form message in the format string, so a message containing
/// separator bytes cannot shift the parse.
pub fn log_commits_detailed(
    repo: &Path,
    inclusions: &[String],
    exclusions: &[String],
    limit: usize,
) -> Vec<CommitDetail> {
    if inclusions.is_empty() {
        return Vec::new();
    }
    let p = repo.to_string_lossy();
    let fmt = "--format=%H%x1f%an%x1f%ae%x1f%ad%x1f%B%x1e";
    let n = format!("-n{limit}");
    // `usize::MAX` means "no limit": git's own `-n` parser is not
    // asked to swallow a platform-sized number (see
    // `log_commits_detailed_all`, used by the history rescan).
    let mut args: Vec<&str> = vec!["-C", &p, "log"];
    if limit != usize::MAX {
        args.push(&n);
    }
    args.extend(["--date=format:%Y-%m-%d", fmt]);
    args.extend(inclusions.iter().map(|s| s.as_str()));
    if !exclusions.is_empty() {
        args.push("--not");
        args.extend(exclusions.iter().map(|s| s.as_str()));
    }
    match run_git_ok(&args) {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out);
            let mut commits = Vec::new();
            for record in text.split('\u{1e}') {
                let record = record.trim_start_matches('\n');
                if record.is_empty() {
                    continue;
                }
                let mut parts = record.splitn(5, '\u{1f}');
                let (Some(sha), Some(name), Some(email), Some(date), Some(message)) = (
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                ) else {
                    continue;
                };
                commits.push(CommitDetail {
                    sha: sha.to_string(),
                    message: message.trim_end().to_string(),
                    author_name: name.to_string(),
                    author_email: email.to_string(),
                    author_date: date.to_string(),
                });
            }
            commits
        }
        Err(_) => Vec::new(),
    }
}

/// All commits reachable from `inclusions` (no count limit), for
/// the history rescan (`okuninushi rescan-refs`).
pub fn log_commits_detailed_all(
    repo: &Path,
    inclusions: &[String],
    exclusions: &[String],
) -> Vec<CommitDetail> {
    log_commits_detailed(repo, inclusions, exclusions, usize::MAX)
}

/// The newest commit touching `path` at `refname` (the commit
/// bar over a tree listing; an empty path means the ref tip).
pub fn last_commit_for_path(
    repo: &Path,
    refname: &str,
    path: &str,
) -> Option<CommitInfo> {
    let sha = resolve_commit(repo, refname)?;
    let p = repo.to_string_lossy();
    let fmt = "--format=%H%x1f%an%x1f%at%x1f%s";
    let mut args: Vec<&str> = vec!["-C", &p, "log", "-1", fmt, &sha];
    if !path.is_empty() {
        args.push("--");
        args.push(path);
    }
    let out = run_git_ok(&args).ok()?;
    let text = String::from_utf8_lossy(&out);
    let line = text.lines().next()?;
    let parts: Vec<&str> = line.split('\u{1f}').collect();
    if parts.len() != 4 {
        return None;
    }
    Some(CommitInfo {
        sha: parts[0].to_string(),
        author: parts[1].to_string(),
        timestamp: parts[2].parse().unwrap_or(0),
        subject: parts[3].to_string(),
    })
}

/// The newest commit touching each named entry of one directory,
/// from ONE `git log --name-only` walk over the directory
/// (newest first, capped at 300 commits): the first commit that
/// mentions a path under an entry is that entry's last commit,
/// and the walk's output is discarded as soon as every entry is
/// resolved. Entries never touched within the cap are absent
/// from the map (callers render an empty cell), so a huge or
/// deep history cannot make a directory listing expensive.
pub fn last_commits_for_entries(
    repo: &Path,
    refname: &str,
    dir_path: &str,
    entry_names: &[String],
) -> std::collections::HashMap<String, CommitInfo> {
    let mut out_map = std::collections::HashMap::new();
    if entry_names.is_empty() {
        return out_map;
    }
    let Some(sha) = resolve_commit(repo, refname) else {
        return out_map;
    };
    let p = repo.to_string_lossy();
    let fmt = "--format=%H%x1f%an%x1f%at%x1f%s%x1e";
    let mut args: Vec<&str> = vec![
        "-C", &p, "-c", "core.quotepath=false", "log", "-n300", fmt,
        "--name-only", &sha,
    ];
    if !dir_path.is_empty() {
        args.push("--");
        args.push(dir_path);
    }
    let Ok(out) = run_git_ok(&args) else {
        return out_map;
    };
    let text = String::from_utf8_lossy(&out);
    let prefix = if dir_path.is_empty() {
        String::new()
    } else {
        format!("{dir_path}/")
    };
    let wanted: std::collections::HashSet<&str> =
        entry_names.iter().map(|s| s.as_str()).collect();
    for record in text.split('\u{1e}') {
        if out_map.len() == wanted.len() {
            break;
        }
        let record = record.trim_start_matches('\n');
        if record.is_empty() {
            continue;
        }
        let mut lines = record.lines();
        let Some(head) = lines.next() else { continue };
        let parts: Vec<&str> = head.split('\u{1f}').collect();
        if parts.len() != 4 {
            continue;
        }
        let info = CommitInfo {
            sha: parts[0].to_string(),
            author: parts[1].to_string(),
            timestamp: parts[2].parse().unwrap_or(0),
            subject: parts[3].to_string(),
        };
        for name in lines {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let rel = name.strip_prefix(&prefix).unwrap_or(name);
            let entry = rel.split('/').next().unwrap_or("");
            if wanted.contains(entry) && !out_map.contains_key(entry) {
                out_map.insert(entry.to_string(), info.clone());
                if out_map.len() == wanted.len() {
                    break;
                }
            }
        }
    }
    out_map
}

/// One line of `git blame` output.
#[derive(Debug, Clone)]
pub struct BlameLine {
    pub sha: String,
    pub author: String,
    pub timestamp: i64,
    pub line_no: usize,
    pub text: String,
}

/// Blame for one file at a ref, from `git blame --porcelain`
/// (one subprocess for the whole file). Boundary commits keep
/// their `^`-prefixed SHA in the output; the prefix is stripped.
pub fn blame(repo: &Path, refname: &str, path: &str) -> Result<Vec<BlameLine>, String> {
    let sha = resolve_commit(repo, refname).ok_or_else(|| "unknown ref".to_string())?;
    let p = repo.to_string_lossy();
    let spec = format!("{sha}");
    let out = run_git_ok(&[
        "-C", &p, "-c", "core.quotepath=false", "blame", "--porcelain", &spec, "--", path,
    ])?;
    let text = String::from_utf8_lossy(&out);
    let mut lines: Vec<BlameLine> = Vec::new();
    let mut cur: Option<BlameLine> = None;
    for raw in text.lines() {
        if let Some(content) = raw.strip_prefix('\t') {
            if let Some(mut b) = cur.take() {
                b.text = content.to_string();
                lines.push(b);
            }
            continue;
        }
        let mut parts = raw.splitn(4, ' ');
        let head = parts.next().unwrap_or("");
        if head.len() >= 7 && head.trim_start_matches('^').chars().all(|c| c.is_ascii_hexdigit()) {
            if parts.next().is_some() {
                let orig: usize = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let _ = orig;
                cur = Some(BlameLine {
                    sha: head.trim_start_matches('^').to_string(),
                    author: String::new(),
                    timestamp: 0,
                    line_no: lines.len() + 1,
                    text: String::new(),
                });
                continue;
            }
        }
        if let Some(b) = cur.as_mut() {
            if let Some(v) = raw.strip_prefix("author ") {
                b.author = v.to_string();
            } else if let Some(v) = raw.strip_prefix("author-time ") {
                b.timestamp = v.parse().unwrap_or(0);
            }
        }
    }
    Ok(lines)
}

pub fn is_valid_sha(s: &str) -> bool {
    (s.len() == 40 || (s.len() >= 7 && s.len() < 40))
        && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Reject path traversal in tree/blob paths coming from the web UI.
pub fn valid_repo_path(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains('\\')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

pub fn repo_disk_path(repos_dir: &Path, project_key: &str, repo_name: &str) -> PathBuf {
    repos_dir.join(project_key).join(format!("{repo_name}.git"))
}

// ---------- branches, diffs and merges ----------

/// Resolve a branch name to its tip commit, if the branch exists.
pub fn branch_tip(repo: &Path, branch: &str) -> Option<String> {
    let p = repo.to_string_lossy();
    let spec = format!("refs/heads/{branch}");
    run_git_ok(&["-C", &p, "rev-parse", "--verify", "--quiet", &spec])
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The commit a fully spelled ref points at, if it exists.
pub fn ref_tip(repo: &Path, refname: &str) -> Option<String> {
    let p = repo.to_string_lossy();
    run_git_ok(&["-C", &p, "rev-parse", "--verify", "--quiet", refname])
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Fetch one ref from another repository on the same disk into a
/// local ref (force-updated). Used to materialize a fork's head
/// branch inside the upstream repository for cross-repository
/// pull requests (`refs/pull-heads/<pr id>`), and by fork sync.
/// A local fetch copies the missing objects; the source is never
/// modified.
pub fn fetch_ref(repo: &Path, from: &Path, src_ref: &str, dst_ref: &str) -> bool {
    let p = repo.to_string_lossy();
    let f = from.to_string_lossy();
    let spec = format!("+{src_ref}:{dst_ref}");
    run_git_ok(&["-C", &p, "fetch", "--no-tags", "--quiet", &f, &spec]).is_ok()
}

/// The best common ancestor of two commits, if any.
pub fn merge_base(repo: &Path, a: &str, b: &str) -> Option<String> {
    let p = repo.to_string_lossy();
    run_git_ok(&["-C", &p, "merge-base", a, b])
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Unified diff of `head` against the merge base of `base` and `head`
/// (the three-dot form, i.e. what a pull request shows). Truncated.
pub fn diff_between(repo: &Path, base: &str, head: &str) -> Result<String, String> {
    diff_between_ctx(repo, base, head, 3)
}

/// Like `diff_between`, with an explicit unified-context size. The
/// PR page's "changed lines only" view passes 0: the
/// diff then carries no context lines at all, and the renderer
/// suppresses what little remains.
pub fn diff_between_ctx(
    repo: &Path,
    base: &str,
    head: &str,
    context: u32,
) -> Result<String, String> {
    let p = repo.to_string_lossy();
    let range = format!("{base}...{head}");
    let ctx_arg = format!("-U{context}");
    // Diff header paths must stay raw: pulls_web::parse_diff reads
    // the ---/+++ lines, and C-style quoting would hand it escaped
    // names ("\350\250\255...") instead of the real path.
    let out = run_git_ok(&[
        "-C",
        &p,
        "-c",
        "core.quotepath=false",
        "diff",
        &ctx_arg,
        &range,
    ])?;
    let mut text = String::from_utf8_lossy(&out).to_string();
    const MAX: usize = 400 * 1024;
    if text.len() > MAX {
        text.truncate(MAX);
        text.push_str("\n... (truncated)\n");
    }
    Ok(text)
}

/// Unified diff between two already-resolved commits (the two-dot
/// form). Used for the "changes since your last review" view, where
/// both endpoints are recorded SHAs, not branch names. Truncated.
pub fn diff_range(repo: &Path, from_sha: &str, to_sha: &str) -> Result<String, String> {
    diff_range_ctx(repo, from_sha, to_sha, 3)
}

/// Like `diff_range`, with an explicit unified-context size (see
/// `diff_between_ctx`).
pub fn diff_range_ctx(
    repo: &Path,
    from_sha: &str,
    to_sha: &str,
    context: u32,
) -> Result<String, String> {
    let p = repo.to_string_lossy();
    let range = format!("{from_sha}..{to_sha}");
    let ctx_arg = format!("-U{context}");
    // See diff_between_ctx: raw paths in the diff headers.
    let out = run_git_ok(&[
        "-C",
        &p,
        "-c",
        "core.quotepath=false",
        "diff",
        &ctx_arg,
        &range,
    ])?;
    let mut text = String::from_utf8_lossy(&out).to_string();
    const MAX: usize = 400 * 1024;
    if text.len() > MAX {
        text.truncate(MAX);
        text.push_str("\n... (truncated)\n");
    }
    Ok(text)
}

/// The paths a single commit changed, relative to its first
/// parent (a root commit reports its whole tree). Used by the CI
/// `when.paths` filter (DESIGN.md 5.44). Merge commits diff
/// against their first parent, like the PR view. Capped at 1000
/// entries; an unreadable commit yields an empty list (path
/// filters then simply do not match).
pub fn changed_paths(repo: &Path, sha: &str) -> Vec<String> {
    let p = repo.to_string_lossy().to_string();
    let out = run_git_ok(&[
        "-C",
        &p,
        "-c",
        "core.quotepath=false",
        "diff",
        "--name-only",
        &format!("{sha}^!"),
    ])
    .or_else(|_| {
        run_git_ok(&[
            "-C",
            &p,
            "-c",
            "core.quotepath=false",
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-only",
            "-r",
            sha,
        ])
    });
    match out {
        Ok(bytes) => String::from_utf8_lossy(&bytes)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .take(1000)
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[derive(Debug, Clone)]
pub struct GrepHit {
    pub path: String,
    pub line: i64,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct GrepOutcome {
    /// At most `limit` hits.
    pub hits: Vec<GrepHit>,
    /// Total matching lines found (exact unless the raw output had
    /// to be byte-capped, in which case it is a lower bound).
    pub total: usize,
    /// True when more matches exist than are returned, so the UI
    /// can say so instead of silently truncating.
    pub truncated: bool,
    /// Set when git rejected the search (e.g. an invalid pattern).
    pub error: Option<String>,
}

/// Search the tree of `refname` with `git grep -n` (no index is
/// kept; the repository is small enough for a live scan). The ref is
/// resolved to a SHA first and the pattern is passed after `-e`, so
/// neither can be parsed as a git option (see resolve_commit).
pub fn grep_code(
    repo: &Path,
    refname: &str,
    pattern: &str,
    fixed: bool,
    ignore_case: bool,
    limit: usize,
) -> GrepOutcome {
    let empty = |error: Option<String>| GrepOutcome {
        hits: Vec::new(),
        total: 0,
        truncated: false,
        error,
    };
    let sha = match resolve_commit(repo, refname) {
        Some(s) => s,
        None => return empty(Some("unknown ref".to_string())),
    };
    let p = repo.to_string_lossy();
    // `-z`: the separators after the path and the line number become
    // NUL and the path is raw bytes. Without it, git C-style quotes
    // non-ASCII paths, and a path containing ':' or digits would be
    // ambiguous to split out of the plain "<rev>:<path>:<line>:"
    // prefix.
    let mut args: Vec<&str> = vec!["-C", &p, "grep", "-n", "-I", "-z"];
    if fixed {
        args.push("-F");
    }
    if ignore_case {
        args.push("-i");
    }
    args.push("-e");
    args.push(pattern);
    args.push(&sha);
    let out = match run_git(&args) {
        Ok(o) => o,
        Err(e) => return empty(Some(e)),
    };
    match out.status.code() {
        Some(0) => {}
        // git grep exits 1 when nothing matched — not an error.
        Some(1) => return empty(None),
        _ => {
            let msg = String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("git grep failed")
                .trim()
                .to_string();
            return empty(Some(msg));
        }
    }
    let mut bytes = out.stdout;
    let mut byte_capped = false;
    const BYTE_CAP: usize = 16 * 1024 * 1024;
    if bytes.len() > BYTE_CAP {
        bytes.truncate(BYTE_CAP);
        byte_capped = true;
    }
    // With `-z` each match is one \n-terminated record:
    // "<sha>:<path>\0<lineno>\0<text>". The path is raw bytes, so a
    // Japanese (or colon- or space-containing) path parses exactly.
    let prefix = format!("{sha}:").into_bytes();
    let mut hits: Vec<GrepHit> = Vec::new();
    let mut total = 0usize;
    for raw_line in bytes.split(|b| *b == b'\n') {
        // Match the old line-based behaviour for CRLF content.
        let line = match raw_line.strip_suffix(b"\r") {
            Some(l) => l,
            None => raw_line,
        };
        let rest = match line.strip_prefix(prefix.as_slice()) {
            Some(r) => r,
            None => continue,
        };
        let nul1 = match rest.iter().position(|b| *b == 0) {
            Some(n) => n,
            None => continue,
        };
        let after_path = &rest[nul1 + 1..];
        let nul2 = match after_path.iter().position(|b| *b == 0) {
            Some(n) => n,
            None => continue,
        };
        let lineno: i64 = match std::str::from_utf8(&after_path[..nul2])
            .ok()
            .and_then(|s| s.parse().ok())
        {
            Some(n) => n,
            None => continue,
        };
        total += 1;
        if hits.len() < limit {
            hits.push(GrepHit {
                path: String::from_utf8_lossy(&rest[..nul1]).into_owned(),
                line: lineno,
                text: String::from_utf8_lossy(&after_path[nul2 + 1..]).into_owned(),
            });
        }
    }
    GrepOutcome {
        truncated: byte_capped || total > hits.len(),
        hits,
        total,
        error: None,
    }
}

/// Result of `git merge-tree --write-tree`: either a cleanly merged
/// tree, or a conflict (the tree written still contains conflict
/// markers; only the flag matters to callers).
pub enum MergeTree {
    Clean(String),
    Conflict,
}

/// Compute the merge of `source` into `target` without touching any
/// ref. Requires git >= 2.38 for `merge-tree --write-tree`.
pub fn merge_tree(repo: &Path, target: &str, source: &str) -> Result<MergeTree, String> {
    let p = repo.to_string_lossy();
    let out = run_git(&["-C", &p, "merge-tree", "--write-tree", target, source])?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let tree = stdout.lines().next().unwrap_or("").trim().to_string();
    if out.status.success() {
        if tree.is_empty() {
            return Err("merge-tree produced no tree".to_string());
        }
        Ok(MergeTree::Clean(tree))
    } else {
        // Exit code 1 from merge-tree --write-tree means conflicts.
        Ok(MergeTree::Conflict)
    }
}

/// Create a commit object pointing at `tree` with the given parents.
/// Author/committer identity is passed explicitly (no repo config is
/// consulted), which is what the web-initiated merge needs.
pub fn commit_tree(
    repo: &Path,
    tree: &str,
    parents: &[String],
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<String, String> {
    let p = repo.to_string_lossy();
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(&*p).arg("commit-tree").arg(tree);
    for parent in parents {
        cmd.arg("-p").arg(parent);
    }
    cmd.arg("-m").arg(message);
    cmd.env("GIT_AUTHOR_NAME", author_name)
        .env("GIT_AUTHOR_EMAIL", author_email)
        .env("GIT_COMMITTER_NAME", author_name)
        .env("GIT_COMMITTER_EMAIL", author_email);
    let out = cmd.output().map_err(|e| format!("git spawn failed: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Move a ref to `new_sha`, but only if it still points at `old_sha`
/// (compare-and-swap, so a concurrent push cannot be silently lost).
pub fn update_ref(repo: &Path, refname: &str, new_sha: &str, old_sha: &str) -> Result<(), String> {
    let p = repo.to_string_lossy();
    run_git_ok(&["-C", &p, "update-ref", refname, new_sha, old_sha])?;
    Ok(())
}

/// Delete a branch ref. The branch name comes from server-side data
/// (a pull request row), and the ref is built as `refs/heads/<name>`
/// so it can never be parsed as a git option.
pub fn delete_branch(repo: &Path, branch: &str) -> Result<(), String> {
    let p = repo.to_string_lossy();
    let refname = format!("refs/heads/{branch}");
    run_git_ok(&["-C", &p, "update-ref", "-d", &refname])?;
    Ok(())
}

/// Delete an arbitrary fully spelled ref (e.g. a temporary
/// `refs/pull-heads/tmp-*` materialization).
pub fn delete_ref(repo: &Path, refname: &str) -> Result<(), String> {
    let p = repo.to_string_lossy();
    run_git_ok(&["-C", &p, "update-ref", "-d", refname])?;
    Ok(())
}

/// Whether `name` is a valid tag name (delegated to
/// `git check-ref-format`, the same rules receive-pack enforces).
pub fn valid_tag_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('-') {
        return false;
    }
    let full = format!("refs/tags/{name}");
    run_git(&["check-ref-format", &full])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The commit a tag points at (through annotated tag objects).
pub fn tag_commit(repo: &Path, name: &str) -> Option<String> {
    resolve_commit(repo, &format!("refs/tags/{name}"))
}

/// Create a lightweight tag at the commit `target` resolves to.
/// Fails when the tag already exists (compare-and-swap against
/// the zero SHA) or the target does not resolve. The name is
/// validated with check-ref-format first and the ref is always
/// spelled `refs/tags/<name>`, so it can never be parsed as a
/// git option.
pub fn create_tag(repo: &Path, name: &str, target: &str) -> Result<String, String> {
    if !valid_tag_name(name) {
        return Err(format!("invalid tag name: {name}"));
    }
    let sha = resolve_commit(repo, target)
        .ok_or_else(|| format!("target does not resolve: {target}"))?;
    let refname = format!("refs/tags/{name}");
    update_ref(repo, &refname, &sha, ZERO_SHA_FOR_CAS)?;
    Ok(sha)
}

const ZERO_SHA_FOR_CAS: &str = "0000000000000000000000000000000000000000";

/// Make a string safe for use inside a download file name:
/// anything outside [A-Za-z0-9._-] becomes '-'. Used for the
/// `<repo>-<ref>` part of archive downloads, where a ref like
/// `feature/x` must not leak a path separator into the name.
pub fn sanitize_filename_part(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if out.is_empty() || out.chars().all(|c| c == '.') {
        out = "ref".to_string();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A throwaway repository holding a Japanese directory and file
    /// name, a space-containing file name and one plain file, all
    /// committed on `main`, plus a Japanese-named branch. Regression
    /// fixture for Git path quoting: plain `git ls-tree`
    /// C-style quotes these names ("\350\250\255..."), so every
    /// reader in this module must opt out of quoting itself.
    fn japanese_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "okuninushi-gitops-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main", "."]);
        git(&dir, &["config", "user.email", "t@example.com"]);
        git(&dir, &["config", "user.name", "Test"]);
        fs::create_dir_all(dir.join("設定フォルダ")).unwrap();
        fs::write(
            dir.join("設定フォルダ").join("SuperCard設定メモ.txt"),
            "supercard hello\n",
        )
        .unwrap();
        fs::write(dir.join("スペース 入り ファイル.txt"), "space file\n").unwrap();
        fs::write(dir.join("plain.txt"), "plain hello\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["-c", "commit.gpgsign=false", "commit", "-qm", "initial"]);
        git(&dir, &["branch", "日本語ブランチ"]);
        git(&dir, &["tag", "v1.0"]);
        dir
    }

    #[test]
    fn create_tag_points_at_target_and_refuses_duplicates() {
        // (The fixture already carries a tag named v1.0.)
        let repo = japanese_repo("tag");
        let sha = create_tag(&repo, "v9.9", "main").unwrap();
        assert_eq!(tag_commit(&repo, "v9.9"), Some(sha.clone()));
        assert!(list_tags(&repo).contains(&"v9.9".to_string()));
        // A second creation of the same tag must fail (CAS), and
        // an invalid name must never reach git.
        assert!(create_tag(&repo, "v9.9", "main").is_err());
        assert!(create_tag(&repo, "v1.0", "main").is_err());
        assert!(create_tag(&repo, "-bad..name", "main").is_err());
        assert!(create_tag(&repo, "v2.0", "no-such-ref").is_err());
        assert!(valid_tag_name("release/1.0"));
        assert!(!valid_tag_name(""));
        assert!(!valid_tag_name("-x"));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn sanitize_filename_part_flattens_separators() {
        assert_eq!(sanitize_filename_part("v1.0.0"), "v1.0.0");
        assert_eq!(sanitize_filename_part("feature/x"), "feature-x");
        assert_eq!(sanitize_filename_part("release/1.0 beta"), "release-1.0-beta");
        assert_eq!(sanitize_filename_part("..."), "ref");
        assert_eq!(sanitize_filename_part(""), "ref");
    }

    #[test]
    fn list_tree_returns_raw_japanese_names() {
        let repo = japanese_repo("tree");
        let entries = list_tree(&repo, "main", "").unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"設定フォルダ"), "names: {names:?}");
        assert!(names.contains(&"スペース 入り ファイル.txt"), "names: {names:?}");
        assert!(names.contains(&"plain.txt"), "names: {names:?}");
        assert!(
            names.iter().all(|n| !n.contains('\\')),
            "escaped name leaked through: {names:?}"
        );
        let dir_entry = entries.iter().find(|e| e.name == "設定フォルダ").unwrap();
        assert_eq!(dir_entry.kind, "tree");
        let sub = list_tree(&repo, "main", "設定フォルダ").unwrap();
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].name, "SuperCard設定メモ.txt");
        assert_eq!(sub[0].kind, "blob");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn grep_code_returns_raw_japanese_path() {
        let repo = japanese_repo("grep");
        let outcome = grep_code(&repo, "main", "hello", true, false, 10);
        assert!(outcome.error.is_none(), "error: {:?}", outcome.error);
        let jp = outcome
            .hits
            .iter()
            .find(|h| h.path == "設定フォルダ/SuperCard設定メモ.txt")
            .unwrap_or_else(|| panic!("no Japanese hit in {:?}", outcome.hits));
        assert_eq!(jp.line, 1);
        assert_eq!(jp.text, "supercard hello");
        assert!(outcome.hits.iter().any(|h| h.path == "plain.txt"));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn branches_and_ref_tips_use_raw_names() {
        let repo = japanese_repo("refs");
        let branches = list_branches(&repo);
        assert!(branches.contains(&"日本語ブランチ".to_string()), "{branches:?}");
        assert!(branches.contains(&"main".to_string()), "{branches:?}");
        let tips = ref_tips(&repo);
        let jp = tips
            .iter()
            .find(|(name, _)| name == "refs/heads/日本語ブランチ")
            .unwrap_or_else(|| panic!("no Japanese tip in {tips:?}"));
        assert_eq!(jp.1.len(), 40);
        assert!(jp.1.chars().all(|c| c.is_ascii_hexdigit()));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn tags_are_listed_and_resolve_as_refs() {
        let repo = japanese_repo("tags");
        let tags = list_tags(&repo);
        assert_eq!(tags, vec!["v1.0".to_string()]);
        // A tag works anywhere a branch ref does (tree listing
        // resolves it through resolve_commit like any other ref).
        let entries = list_tree(&repo, "v1.0", "").unwrap();
        assert!(entries.iter().any(|e| e.name == "plain.txt"));
        // ... and an annotated tag resolves to its commit too.
        git(&repo, &["tag", "-a", "-m", "release two", "v2.0"]);
        assert!(list_tags(&repo).contains(&"v2.0".to_string()));
        assert!(resolve_commit(&repo, "v2.0").is_some());
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn diff_headers_use_raw_paths() {
        let repo = japanese_repo("diff");
        let first = resolve_commit(&repo, "main").unwrap();
        fs::write(
            repo.join("設定フォルダ").join("SuperCard設定メモ.txt"),
            "supercard hello\nchanged\n",
        )
        .unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["-c", "commit.gpgsign=false", "commit", "-qm", "change"]);
        let second = resolve_commit(&repo, "main").unwrap();
        let diff = diff_range(&repo, &first, &second).unwrap();
        assert!(
            diff.contains("設定フォルダ/SuperCard設定メモ.txt"),
            "diff lacks the raw path:\n{diff}"
        );
        assert!(!diff.contains("\\350"), "escaped path in diff:\n{diff}");
        let shown = show_commit(&repo, &second).unwrap();
        assert!(
            shown.contains("設定フォルダ/SuperCard設定メモ.txt"),
            "show lacks the raw path:\n{shown}"
        );
        assert!(!shown.contains("\\350"), "escaped path in show:\n{shown}");
        let _ = fs::remove_dir_all(&repo);
    }
}
