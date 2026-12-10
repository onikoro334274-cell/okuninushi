//! GitLab-style command-line backup / restore for a whole Okuninushi
//! instance (`okuninushi backup ...`), plus the server lock file that
//! keeps these commands — and a second server — away from a live
//! data directory.
//!
//! Backup format: a single uncompressed ustar archive.
//!
//! ```text
//! manifest.json   first entry: format id + version, creation time,
//!                 okuninushi version, and for every payload file its
//!                 size and SHA-256 (plus the symlink list)
//! okuninushi.db       the Omoikane database file
//! okuninushi.db.jrn-*/.jai-*
//!                 Omoikane journal segment files (the archived change
//!                 journal), when present
//! repos/**        bare Git repositories
//! wiki_files/**   wiki attachments
//! plugins/**      plugins installed into the data directory, if any
//! ```
//!
//! Nothing else lives in the data directory that a backup needs:
//! the full-text search documents are a table inside `okuninushi.db`
//! (rebuilt on boot when empty) and the full-text inverted index is
//! in-memory derived data, rebuilt lazily by Omoikane.
//!
//! Safety model (see README "バックアップ／リストア"):
//! - `create` refuses to run against a data directory whose server
//!   is live (detected via `okuninushi.lock`, written by `serve`);
//!   `--allow-running` overrides with a warning — the DB copy is
//!   crash-consistent by Omoikane's design, but a repository caught
//!   mid-push may be inconsistent.
//! - `restore` requires `--yes`, never runs against a live server,
//!   verifies the whole archive (manifest, per-file SHA-256, and a
//!   full Omoikane replay of the bundled database) *before* touching
//!   the data directory, takes a `pre-restore` backup of the current
//!   state first, and swaps the new tree in via directory renames.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::Config;

pub const LOCK_FILE: &str = "okuninushi.lock";
const MANIFEST_NAME: &str = "manifest.json";
const FORMAT_VERSION: u64 = 1;
/// Components of the data directory that make up an instance, in
/// walk order (the database file itself is handled separately).
/// "ci" carries the CI job logs.
/// "lfs" carries the Git LFS objects when OKUNINUSHI_LFS_DIR is unset
/// (an LFS store placed elsewhere must be backed up separately).
const DIR_COMPONENTS: [&str; 5] = ["repos", "wiki_files", "plugins", "ci", "lfs"];

// ---------------------------------------------------------------- time

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// (year, month, day, hour, minute, second) in UTC for a unix time.
/// Civil-from-days conversion after Howard Hinnant's algorithm.
fn civil_from_unix(unix: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (
        year,
        m,
        d,
        (secs / 3600) as u32,
        ((secs % 3600) / 60) as u32,
        (secs % 60) as u32,
    )
}

fn iso_utc(unix: u64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(unix);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

fn yyyymmdd(unix: u64) -> String {
    let (y, mo, d, ..) = civil_from_unix(unix);
    format!("{y:04}{mo:02}{d:02}")
}

// ------------------------------------------------------- server lock

/// What the lock file in a data directory says about a server.
#[derive(Debug, PartialEq)]
pub enum LockState {
    /// No lock file: no server (that we know of) is running.
    Absent,
    /// Lock file names a live process.
    Live(u32),
    /// Lock file names a process that no longer exists.
    Stale,
    /// A lock file exists but we cannot tell whether its owner is
    /// alive (unparsable content, or no /proc to check against).
    Unverifiable,
}

pub fn lock_state(data_dir: &Path) -> LockState {
    let path = data_dir.join(LOCK_FILE);
    if path.symlink_metadata().is_err() {
        return LockState::Absent;
    }
    let Ok(content) = fs::read_to_string(&path) else {
        return LockState::Unverifiable;
    };
    let Some(pid) = content
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<u32>().ok())
        .filter(|&p| p > 0)
    else {
        return LockState::Unverifiable;
    };
    if Path::new("/proc").is_dir() {
        if Path::new(&format!("/proc/{pid}")).exists() {
            LockState::Live(pid)
        } else {
            LockState::Stale
        }
    } else {
        LockState::Unverifiable
    }
}

/// Claim the data directory for a starting server. Refuses when
/// another live server already holds it (two servers appending to
/// one Omoikane file would corrupt each other's state — Omoikane has no
/// inter-process lock).
pub fn write_lock(data_dir: &Path) -> Result<(), String> {
    if let LockState::Live(pid) = lock_state(data_dir) {
        return Err(format!(
            "another okuninushi server (pid {pid}) is already running on data directory {}; \
             refusing to start a second one",
            data_dir.display()
        ));
    }
    fs::create_dir_all(data_dir).map_err(|e| format!("create {}: {e}", data_dir.display()))?;
    let path = data_dir.join(LOCK_FILE);
    let mut f = File::create(&path).map_err(|e| format!("create {}: {e}", path.display()))?;
    writeln!(f, "{}", std::process::id())
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(())
}

pub fn remove_lock(data_dir: &Path) {
    let _ = fs::remove_file(data_dir.join(LOCK_FILE));
}

/// Gate used by the backup commands. `what` is the command name for
/// error messages. A live server blocks `create` unless
/// `allow_running`; it always blocks `restore`.
fn check_not_running(data_dir: &Path, what: &str, allow_running: bool) -> Result<(), String> {
    match lock_state(data_dir) {
        LockState::Absent | LockState::Stale => Ok(()),
        LockState::Live(pid) => {
            if allow_running {
                eprintln!(
                    "okuninushi backup: warning: a server (pid {pid}) is running on {}; \
                     taking a hot backup anyway (--allow-running)",
                    data_dir.display()
                );
                Ok(())
            } else {
                Err(format!(
                    "a server (pid {pid}) appears to be running on data directory {}; \
                     stop it before running `backup {what}`, or pass --allow-running \
                     (create only) if you accept a hot backup",
                    data_dir.display()
                ))
            }
        }
        LockState::Unverifiable => {
            if allow_running {
                eprintln!(
                    "okuninushi backup: warning: {} has a lock file whose owner cannot be \
                     verified; proceeding anyway (--allow-running)",
                    data_dir.display()
                );
                Ok(())
            } else {
                Err(format!(
                    "data directory {} has a lock file ({LOCK_FILE}) whose owner cannot be \
                     verified as stopped; if no server is running on it, remove the lock \
                     file and retry",
                    data_dir.display()
                ))
            }
        }
    }
}

// ---------------------------------------------------------------- misc

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(f) = File::open(dir) {
            let _ = f.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Force owner-only permissions on a whole data tree:
/// directories become 0700 and files become
/// 0600 (0700 when the file carries an execute bit, e.g. a plugin
/// helper, so executability survives without opening access).
/// Symlinks are not followed and not chmodded.
///
/// Why normalise instead of preserving the pre-restore (or
/// archived) modes: extraction used to take each entry's mode
/// from the archive and the staging directory's mode from the
/// process umask, so a restore on a machine with umask 002 landed
/// the data directory at 0775 — group-readable database, journals
/// and repositories. The data
/// directory's confidentiality must not depend on where the
/// backup was taken or on the restoring shell's umask, so
/// restore always ends in the documented state (README: data
/// directory 700, owner only). Errors are reported but a single
/// un-chmoddable entry does not fail the restore — the caller
/// surfaces the first error as a warning.
#[cfg(unix)]
fn enforce_private_permissions(root: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fn walk(dir: &Path) -> Result<(), String> {
        for entry in fs::read_dir(dir).map_err(|e| format!("read dir {}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("read dir {}: {e}", dir.display()))?;
            let path = entry.path();
            let md = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat {}: {e}", path.display()))?;
            let ft = md.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("chmod {}: {e}", path.display()))?;
                walk(&path)?;
            } else if ft.is_file() {
                let executable = md.permissions().mode() & 0o111 != 0;
                let mode = if executable { 0o700 } else { 0o600 };
                fs::set_permissions(&path, fs::Permissions::from_mode(mode))
                    .map_err(|e| format!("chmod {}: {e}", path.display()))?;
            }
        }
        Ok(())
    }
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod {}: {e}", root.display()))?;
    walk(root)
}

#[cfg(not(unix))]
fn enforce_private_permissions(_root: &Path) -> Result<(), String> {
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

#[cfg(unix)]
fn file_mode(md: &fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    md.mode() & 0o7777
}
#[cfg(not(unix))]
fn file_mode(_md: &fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
fn file_mtime(md: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    md.mtime().max(0) as u64
}
#[cfg(not(unix))]
fn file_mtime(md: &fs::Metadata) -> u64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ------------------------------------------------- minimal JSON (for
// the manifest; objects / arrays / strings / numbers / bool / null)

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum JVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JVal>),
    Obj(Vec<(String, JVal)>),
}

impl JVal {
    pub(crate) fn get(&self, key: &str) -> Option<&JVal> {
        match self {
            JVal::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            JVal::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_u64(&self) -> Option<u64> {
        match self {
            JVal::Num(n) if *n >= 0.0 && n.fract() == 0.0 => Some(*n as u64),
            _ => None,
        }
    }
    pub(crate) fn as_arr(&self) -> Option<&Vec<JVal>> {
        match self {
            JVal::Arr(a) => Some(a),
            _ => None,
        }
    }
}

struct JParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> JParser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn value(&mut self) -> Result<JVal, String> {
        self.ws();
        match self.peek().ok_or("unexpected end of JSON")? {
            b'{' => {
                self.i += 1;
                let mut pairs = Vec::new();
                self.ws();
                if self.peek() == Some(b'}') {
                    self.i += 1;
                    return Ok(JVal::Obj(pairs));
                }
                loop {
                    self.ws();
                    let key = match self.value()? {
                        JVal::Str(s) => s,
                        _ => return Err("object key is not a string".into()),
                    };
                    self.ws();
                    if self.peek() != Some(b':') {
                        return Err("expected ':' in object".into());
                    }
                    self.i += 1;
                    let val = self.value()?;
                    pairs.push((key, val));
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(JVal::Obj(pairs));
                        }
                        _ => return Err("expected ',' or '}' in object".into()),
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Ok(JVal::Arr(items));
                }
                loop {
                    items.push(self.value()?);
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(JVal::Arr(items));
                        }
                        _ => return Err("expected ',' or ']' in array".into()),
                    }
                }
            }
            b'"' => Ok(JVal::Str(self.string()?)),
            b't' => self.lit("true", JVal::Bool(true)),
            b'f' => self.lit("false", JVal::Bool(false)),
            b'n' => self.lit("null", JVal::Null),
            _ => self.number(),
        }
    }
    fn lit(&mut self, word: &str, val: JVal) -> Result<JVal, String> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(val)
        } else {
            Err(format!("bad literal at byte {}", self.i))
        }
    }
    fn number(&mut self) -> Result<JVal, String> {
        let start = self.i;
        while self.i < self.b.len()
            && matches!(self.b[self.i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
        {
            self.i += 1;
        }
        let text = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| "bad number")?;
        text.parse::<f64>()
            .map(JVal::Num)
            .map_err(|_| format!("bad number: {text}"))
    }
    fn string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected string".into());
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let b = self.peek().ok_or("unterminated string")?;
            self.i += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = self.peek().ok_or("unterminated escape")?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self
                                .b
                                .get(self.i..self.i + 4)
                                .ok_or("bad \\u escape")?;
                            let code = u32::from_str_radix(
                                std::str::from_utf8(hex).map_err(|_| "bad \\u escape")?,
                                16,
                            )
                            .map_err(|_| "bad \\u escape")?;
                            self.i += 4;
                            if (0xD800..0xDC00).contains(&code) {
                                // Possible surrogate pair.
                                if self.b.get(self.i..self.i + 2) == Some(b"\\u") {
                                    if let Some(hex2) = self.b.get(self.i + 2..self.i + 6) {
                                        if let Ok(lo) = u32::from_str_radix(
                                            std::str::from_utf8(hex2).unwrap_or(""),
                                            16,
                                        ) {
                                            if (0xDC00..0xE000).contains(&lo) {
                                                let c = 0x10000
                                                    + ((code - 0xD800) << 10)
                                                    + (lo - 0xDC00);
                                                out.push(
                                                    char::from_u32(c).unwrap_or('\u{fffd}'),
                                                );
                                                self.i += 6;
                                                continue;
                                            }
                                        }
                                    }
                                }
                                out.push('\u{fffd}');
                            } else {
                                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                            }
                        }
                        _ => return Err("bad escape".into()),
                    }
                }
                _ => {
                    // Raw byte: copy the whole UTF-8 sequence verbatim.
                    let mut end = self.i;
                    let need = if b < 0x80 {
                        1
                    } else if b >> 5 == 0b110 {
                        2
                    } else if b >> 4 == 0b1110 {
                        3
                    } else {
                        4
                    };
                    end += need - 1;
                    let chunk = self
                        .b
                        .get(self.i - 1..end)
                        .ok_or("invalid UTF-8 in string")?;
                    out.push_str(
                        std::str::from_utf8(chunk).map_err(|_| "invalid UTF-8 in string")?,
                    );
                    self.i = end;
                }
            }
        }
    }
}

pub(crate) fn parse_json(text: &[u8]) -> Result<JVal, String> {
    let mut p = JParser { b: text, i: 0 };
    let v = p.value()?;
    p.ws();
    if p.i != text.len() {
        return Err("trailing bytes after JSON value".into());
    }
    Ok(v)
}

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

// ------------------------------------------------------------ manifest

/// The parsed manifest of a backup archive.
pub struct Manifest {
    pub created_unix: u64,
    pub created_at: String,
    pub kind: String,
    pub okuninushi_version: String,
    /// (relative path, size, sha256 hex) per payload file.
    pub files: Vec<(String, u64, String)>,
    /// (relative path, target) per symlink.
    pub links: Vec<(String, String)>,
}

impl Manifest {
    fn to_json(&self) -> String {
        let mut s = String::new();
        s.push_str("{\n");
        s.push_str("  \"format\": \"okuninushi-backup\",\n");
        s.push_str(&format!("  \"format_version\": {FORMAT_VERSION},\n"));
        s.push_str(&format!("  \"kind\": \"{}\",\n", json_escape(&self.kind)));
        s.push_str(&format!("  \"created_unix\": {},\n", self.created_unix));
        s.push_str(&format!(
            "  \"created_at\": \"{}\",\n",
            json_escape(&self.created_at)
        ));
        s.push_str(&format!(
            "  \"okuninushi_version\": \"{}\",\n",
            json_escape(&self.okuninushi_version)
        ));
        s.push_str("  \"db_format\": \"OMOIKANE\",\n");
        s.push_str("  \"files\": [");
        for (i, (path, size, sha)) in self.files.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(
                "\n    {{\"path\": \"{}\", \"size\": {size}, \"sha256\": \"{sha}\"}}",
                json_escape(path)
            ));
        }
        if !self.files.is_empty() {
            s.push('\n');
        }
        s.push_str("  ],\n");
        s.push_str("  \"links\": [");
        for (i, (path, target)) in self.links.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(
                "\n    {{\"path\": \"{}\", \"target\": \"{}\"}}",
                json_escape(path),
                json_escape(target)
            ));
        }
        if !self.links.is_empty() {
            s.push('\n');
        }
        s.push_str("  ]\n}\n");
        s
    }

    fn from_json(text: &[u8]) -> Result<Manifest, String> {
        let root = parse_json(text).map_err(|e| format!("manifest is not valid JSON: {e}"))?;
        if root.get("format").and_then(|v| v.as_str()) != Some("okuninushi-backup") {
            return Err("not an okuninushi backup archive (bad manifest format)".into());
        }
        let version = root
            .get("format_version")
            .and_then(|v| v.as_u64())
            .ok_or("manifest has no format_version")?;
        if version != FORMAT_VERSION {
            return Err(format!(
                "unsupported backup format_version {version} (this build understands {FORMAT_VERSION})"
            ));
        }
        let mut files = Vec::new();
        for item in root
            .get("files")
            .and_then(|v| v.as_arr())
            .ok_or("manifest has no files array")?
        {
            let path = item
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or("manifest file entry without path")?
                .to_string();
            let size = item
                .get("size")
                .and_then(|v| v.as_u64())
                .ok_or("manifest file entry without size")?;
            let sha = item
                .get("sha256")
                .and_then(|v| v.as_str())
                .ok_or("manifest file entry without sha256")?
                .to_string();
            files.push((path, size, sha));
        }
        let mut links = Vec::new();
        if let Some(arr) = root.get("links").and_then(|v| v.as_arr()) {
            for item in arr {
                let path = item
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or("manifest link entry without path")?
                    .to_string();
                let target = item
                    .get("target")
                    .and_then(|v| v.as_str())
                    .ok_or("manifest link entry without target")?
                    .to_string();
                links.push((path, target));
            }
        }
        Ok(Manifest {
            created_unix: root
                .get("created_unix")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            created_at: root
                .get("created_at")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            kind: root
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("full")
                .to_string(),
            okuninushi_version: root
                .get("okuninushi_version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            files,
            links,
        })
    }

    fn total_bytes(&self) -> u64 {
        self.files.iter().map(|(_, size, _)| *size).sum()
    }
}

// ----------------------------------------------------------------- tar
//
// Minimal ustar writer/reader: regular files, directories and
// symlinks; names up to 100 bytes, or 255 via the ustar prefix
// field. No pax/GNU extensions — archives this build cannot read
// are rejected, never silently misread.

fn put_octal(field: &mut [u8], value: u64) -> Result<(), String> {
    // Field is NUL-terminated; digits are zero-padded octal.
    let width = field.len() - 1;
    let text = format!("{value:0width$o}", width = width);
    if text.len() > width {
        return Err(format!("value {value} too large for tar field"));
    }
    field[..text.len()].copy_from_slice(text.as_bytes());
    Ok(())
}

fn parse_octal(field: &[u8]) -> Result<u64, String> {
    let mut digits = String::new();
    for &b in field {
        match b {
            0 | b' ' => {
                if !digits.is_empty() {
                    break;
                }
            }
            b'0'..=b'7' => digits.push(b as char),
            _ => return Err("bad octal field in tar header".into()),
        }
    }
    if digits.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(&digits, 8).map_err(|_| "bad octal field in tar header".into())
}

fn split_name(path: &str) -> Result<(String, String), String> {
    if path.len() <= 100 {
        return Ok((String::new(), path.to_string()));
    }
    let bytes = path.as_bytes();
    let mut best: Option<(usize, usize)> = None; // (prefix len, name len)
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'/' {
            let name_len = path.len() - i - 1;
            if i <= 155 && name_len <= 100 && name_len > 0 {
                best = Some((i, name_len));
            }
        }
    }
    let (plen, _) = best.ok_or_else(|| format!("path too long for ustar format: {path}"))?;
    Ok((
        path[..plen].to_string(),
        path[plen + 1..].to_string(),
    ))
}

fn tar_header(
    path: &str,
    mode: u32,
    size: u64,
    mtime: u64,
    typeflag: u8,
    linkname: &str,
) -> Result<[u8; 512], String> {
    if linkname.len() > 100 {
        return Err(format!("symlink target too long for ustar: {linkname}"));
    }
    let (prefix, name) = split_name(path)?;
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    put_octal(&mut h[100..108], mode as u64)?;
    put_octal(&mut h[108..116], 0)?;
    put_octal(&mut h[116..124], 0)?;
    put_octal(&mut h[124..136], size)?;
    put_octal(&mut h[136..148], mtime)?;
    h[156] = typeflag;
    h[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    if !prefix.is_empty() {
        h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    }
    for b in &mut h[148..156] {
        *b = b' ';
    }
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    let chk = format!("{sum:06o}");
    h[148..148 + chk.len()].copy_from_slice(chk.as_bytes());
    h[148 + chk.len()] = 0;
    h[155] = b' ';
    Ok(h)
}

struct TarWriter {
    file: File,
}

impl TarWriter {
    fn add_bytes(&mut self, path: &str, mode: u32, mtime: u64, data: &[u8]) -> Result<(), String> {
        let header = tar_header(path, mode, data.len() as u64, mtime, b'0', "")?;
        self.file
            .write_all(&header)
            .and_then(|()| self.file.write_all(data))
            .map_err(|e| format!("write archive: {e}"))?;
        self.pad(data.len() as u64)
    }

    fn add_file(
        &mut self,
        path: &str,
        mode: u32,
        mtime: u64,
        size: u64,
        src_path: &Path,
    ) -> Result<(), String> {
        let header = tar_header(path, mode, size, mtime, b'0', "")?;
        self.file
            .write_all(&header)
            .map_err(|e| format!("write archive: {e}"))?;
        let mut src = File::open(src_path)
            .map_err(|e| format!("open {}: {e}", src_path.display()))?;
        let copied = std::io::copy(&mut src, &mut self.file)
            .map_err(|e| format!("write archive: {e}"))?;
        if copied != size {
            return Err(format!(
                "{} changed size while being archived ({size} -> {copied})",
                src_path.display()
            ));
        }
        self.pad(size)
    }

    fn add_dir(&mut self, path: &str, mode: u32, mtime: u64) -> Result<(), String> {
        let header = tar_header(path, mode, 0, mtime, b'5', "")?;
        self.file
            .write_all(&header)
            .map_err(|e| format!("write archive: {e}"))
    }

    fn add_symlink(&mut self, path: &str, target: &str, mtime: u64) -> Result<(), String> {
        let header = tar_header(path, 0o777, 0, mtime, b'2', target)?;
        self.file
            .write_all(&header)
            .map_err(|e| format!("write archive: {e}"))
    }

    fn pad(&mut self, size: u64) -> Result<(), String> {
        let rem = size % 512;
        if rem != 0 {
            let zeros = [0u8; 512];
            self.file
                .write_all(&zeros[..(512 - rem) as usize])
                .map_err(|e| format!("write archive: {e}"))?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), String> {
        self.file
            .write_all(&[0u8; 1024])
            .and_then(|()| self.file.sync_all())
            .map_err(|e| format!("write archive: {e}"))
    }
}

#[derive(Debug)]
struct TarEntry {
    path: String,
    typeflag: u8,
    size: u64,
    mode: u32,
    linkname: String,
    data_offset: u64,
}

fn header_str(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// Scan all entry headers of an archive, validating each header's
/// checksum and the archive's overall bounds. Contents are *not*
/// read; use the returned offsets to stream them.
fn scan_tar(file: &mut File) -> Result<Vec<TarEntry>, String> {
    let len = file
        .metadata()
        .map_err(|e| format!("stat archive: {e}"))?
        .len();
    let mut entries = Vec::new();
    let mut pos: u64 = 0;
    loop {
        if pos + 512 > len {
            return Err("archive is truncated (missing end blocks)".into());
        }
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("read archive: {e}"))?;
        let mut h = [0u8; 512];
        file.read_exact(&mut h)
            .map_err(|e| format!("read archive: {e}"))?;
        if h.iter().all(|&b| b == 0) {
            break;
        }
        // Header checksum: the checksum field counts as spaces.
        let stored = parse_octal(&h[148..156])?;
        let mut sum: u32 = 0;
        for (i, &b) in h.iter().enumerate() {
            sum += if (148..156).contains(&i) { b' ' as u32 } else { b as u32 };
        }
        if sum as u64 != stored {
            return Err(format!("tar header checksum mismatch at offset {pos}"));
        }
        if h[124] & 0x80 != 0 {
            return Err("archive uses base-256 sizes, which are not supported".into());
        }
        let name = header_str(&h[0..100]);
        let prefix = header_str(&h[345..500]);
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let size = parse_octal(&h[124..136])?;
        let mode = parse_octal(&h[100..108])? as u32;
        let typeflag = h[156];
        let linkname = header_str(&h[157..257]);
        let data_offset = pos + 512;
        if data_offset + size > len {
            return Err(format!("archive is truncated (entry {path})"));
        }
        entries.push(TarEntry {
            path,
            typeflag,
            size,
            mode,
            linkname,
            data_offset,
        });
        pos = data_offset + size.div_ceil(512) * 512;
    }
    Ok(entries)
}

/// A path stored in an archive must stay inside the data directory:
/// relative, no `.` / `..` / empty components.
fn validate_rel_path(path: &str) -> Result<(), String> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return Err(format!("unsafe path in archive: {path:?}"));
    }
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(format!("unsafe path in archive: {path:?}"));
        }
    }
    Ok(())
}

/// Stream one entry's contents through SHA-256 (and optionally into
/// a writer). Returns the hex digest.
fn hash_entry(
    file: &mut File,
    entry: &TarEntry,
    mut sink: Option<&mut (dyn Write + Send)>,
) -> Result<String, String> {
    file.seek(SeekFrom::Start(entry.data_offset))
        .map_err(|e| format!("read archive: {e}"))?;
    let mut h = Sha256::new();
    let mut left = entry.size;
    let mut buf = [0u8; 64 * 1024];
    while left > 0 {
        let want = (left as usize).min(buf.len());
        let n = file
            .read(&mut buf[..want])
            .map_err(|e| format!("read archive: {e}"))?;
        if n == 0 {
            return Err("archive is truncated".into());
        }
        h.update(&buf[..n]);
        if let Some(w) = sink.as_deref_mut() {
            w.write_all(&buf[..n])
                .map_err(|e| format!("write extracted file: {e}"))?;
        }
        left -= n as u64;
    }
    Ok(hex::encode(h.finalize()))
}

// ------------------------------------------------------------ creation

#[derive(Clone, Copy, PartialEq)]
enum EntryKind {
    File,
    Dir,
    Link,
}

struct Collected {
    rel: String,
    kind: EntryKind,
    size: u64,
    mode: u32,
    mtime: u64,
    link_target: String,
}

/// Walk the data directory's components. Anything outside the known
/// components (lock file, Omoikane compaction temp files, stray files)
/// is deliberately not part of a backup.
fn collect(data_dir: &Path) -> Result<Vec<Collected>, String> {
    let db_path = data_dir.join("okuninushi.db");
    if !db_path.is_file() {
        return Err(format!(
            "no database file at {}; is OKUNINUSHI_DATA_DIR pointing at an Okuninushi data directory?",
            db_path.display()
        ));
    }
    let mut out = Vec::new();
    let md = fs::metadata(&db_path).map_err(|e| format!("stat {}: {e}", db_path.display()))?;
    out.push(Collected {
        rel: "okuninushi.db".to_string(),
        kind: EntryKind::File,
        size: md.len(),
        mode: file_mode(&md),
        mtime: file_mtime(&md),
        link_target: String::new(),
    });
    // Omoikane journal segment files (archived change journal; see the
    // omoikane crate's JournalConfig). They live next to the database
    // file as `okuninushi.db.jrn-<seq>` / `okuninushi.db.jai-<seq>` and are
    // part of the database's state: without them a restore would
    // silently lose the archived journal. In-flight temp files of a
    // running archival (`*.tmp`) are excluded — and backups are
    // normally taken with the server stopped anyway.
    let mut segments: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(data_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if (name.starts_with("okuninushi.db.jrn-") || name.starts_with("okuninushi.db.jai-"))
                && !name.ends_with(".tmp")
            {
                segments.push(name);
            }
        }
    }
    segments.sort();
    for name in segments {
        let md = fs::metadata(data_dir.join(&name))
            .map_err(|e| format!("stat {name}: {e}"))?;
        out.push(Collected {
            rel: name,
            kind: EntryKind::File,
            size: md.len(),
            mode: file_mode(&md),
            mtime: file_mtime(&md),
            link_target: String::new(),
        });
    }
    for comp in DIR_COMPONENTS {
        let root = data_dir.join(comp);
        if root.exists() {
            collect_dir(&root, comp, &mut out)?;
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

fn collect_dir(dir: &Path, rel: &str, out: &mut Vec<Collected>) -> Result<(), String> {
    let md = fs::symlink_metadata(dir).map_err(|e| format!("stat {}: {e}", dir.display()))?;
    out.push(Collected {
        rel: rel.to_string(),
        kind: EntryKind::Dir,
        size: 0,
        mode: file_mode(&md),
        mtime: file_mtime(&md),
        link_target: String::new(),
    });
    let mut names: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("read dir {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("read dir {}: {e}", dir.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("non-UTF-8 file name in {}", dir.display()))?;
        names.push((name, entry.path()));
    }
    names.sort();
    for (name, path) in names {
        let child_rel = format!("{rel}/{name}");
        let md = fs::symlink_metadata(&path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?;
        let ft = md.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&path)
                .map_err(|e| format!("read link {}: {e}", path.display()))?;
            let target = target
                .into_os_string()
                .into_string()
                .map_err(|_| format!("non-UTF-8 symlink target at {child_rel}"))?;
            if Path::new(&target).is_absolute() {
                return Err(format!(
                    "cannot back up absolute symlink {child_rel} -> {target}"
                ));
            }
            out.push(Collected {
                rel: child_rel,
                kind: EntryKind::Link,
                size: 0,
                mode: 0o777,
                mtime: file_mtime(&md),
                link_target: target,
            });
        } else if ft.is_dir() {
            collect_dir(&path, &child_rel, out)?;
        } else if ft.is_file() {
            out.push(Collected {
                rel: child_rel,
                kind: EntryKind::File,
                size: md.len(),
                mode: file_mode(&md),
                mtime: file_mtime(&md),
                link_target: String::new(),
            });
        } else {
            return Err(format!("unsupported file type in data directory: {child_rel}"));
        }
    }
    Ok(())
}

/// Create a backup archive of `data_dir` in `backup_dir` and return
/// its path. `kind` is "full" or "pre-restore". With
/// `skip_lock_check` the caller has already established that no
/// server is running (restore's pre-restore snapshot).
pub fn create_backup(
    data_dir: &Path,
    backup_dir: &Path,
    kind: &str,
    allow_running: bool,
    skip_lock_check: bool,
) -> Result<PathBuf, String> {
    if !skip_lock_check {
        check_not_running(data_dir, "create", allow_running)?;
    }
    let entries = collect(data_dir)?;
    let created = now_unix();
    // First pass: hash every payload file for the manifest.
    let mut manifest = Manifest {
        created_unix: created,
        created_at: iso_utc(created),
        kind: kind.to_string(),
        okuninushi_version: env!("CARGO_PKG_VERSION").to_string(),
        files: Vec::new(),
        links: Vec::new(),
    };
    for e in &entries {
        match e.kind {
            EntryKind::File => {
                let sha = sha256_file(&data_dir.join(&e.rel))?;
                manifest.files.push((e.rel.clone(), e.size, sha));
            }
            EntryKind::Link => {
                manifest.links.push((e.rel.clone(), e.link_target.clone()));
            }
            EntryKind::Dir => {}
        }
    }
    fs::create_dir_all(backup_dir)
        .map_err(|e| format!("create {}: {e}", backup_dir.display()))?;
    let stem = if kind == "pre-restore" {
        format!("{created}_{}_pre-restore", yyyymmdd(created))
    } else {
        format!(
            "{created}_{}_{}",
            yyyymmdd(created),
            env!("CARGO_PKG_VERSION")
        )
    };
    let mut final_path = backup_dir.join(format!("{stem}_okuninushi_backup.tar"));
    let mut n = 2;
    while final_path.exists() {
        final_path = backup_dir.join(format!("{stem}-{n}_okuninushi_backup.tar"));
        n += 1;
    }
    let tmp_path = backup_dir.join(format!(".tmp-{}-backup.tar", std::process::id()));
    let result = (|| -> Result<(), String> {
        let file = File::create(&tmp_path)
            .map_err(|e| format!("create {}: {e}", tmp_path.display()))?;
        let mut tar = TarWriter { file };
        tar.add_bytes(MANIFEST_NAME, 0o644, created, manifest.to_json().as_bytes())?;
        for e in &entries {
            match e.kind {
                EntryKind::Dir => tar.add_dir(&e.rel, e.mode, e.mtime)?,
                EntryKind::File => {
                    tar.add_file(&e.rel, e.mode, e.mtime, e.size, &data_dir.join(&e.rel))?
                }
                EntryKind::Link => tar.add_symlink(&e.rel, &e.link_target, e.mtime)?,
            }
        }
        tar.finish()?;
        fs::rename(&tmp_path, &final_path).map_err(|e| {
            format!(
                "rename {} -> {}: {e}",
                tmp_path.display(),
                final_path.display()
            )
        })?;
        sync_dir(backup_dir);
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(final_path)
}

// --------------------------------------------------------- verification

/// Replay-validate an extracted copy of a backup's database file:
/// opening it must succeed and must not truncate anything (a
/// truncated replay means the archived copy was torn or corrupt).
fn validate_db_copy(db_copy: &Path, original_len: u64) -> Result<(), String> {
    {
        let _db = omoikane::Db::open(db_copy)
            .map_err(|e| format!("the backup's database does not replay cleanly: {e}"))?;
    }
    let after = fs::metadata(db_copy)
        .map_err(|e| format!("stat {}: {e}", db_copy.display()))?
        .len();
    if after != original_len {
        return Err(format!(
            "the backup's database is damaged: replay recovered only {after} of \
             {original_len} bytes (torn or corrupt tail)"
        ));
    }
    Ok(())
}

/// Fully verify an archive: structure, manifest, every file's size
/// and SHA-256, and a replay of the bundled database. Returns the
/// manifest on success; nothing on disk is modified (the database
/// check runs on a throwaway copy).
pub fn verify_archive(archive: &Path) -> Result<Manifest, String> {
    let mut file = File::open(archive).map_err(|e| format!("open {}: {e}", archive.display()))?;
    let entries = scan_tar(&mut file)?;
    let first = entries
        .first()
        .ok_or("archive is empty (no manifest entry)")?;
    if first.path != MANIFEST_NAME || first.typeflag != b'0' {
        return Err("archive does not start with a manifest entry".into());
    }
    if first.size > 64 * 1024 * 1024 {
        return Err("manifest entry is implausibly large".into());
    }
    let mut manifest_bytes = vec![0u8; first.size as usize];
    file.seek(SeekFrom::Start(first.data_offset))
        .map_err(|e| format!("read archive: {e}"))?;
    file.read_exact(&mut manifest_bytes)
        .map_err(|e| format!("read archive: {e}"))?;
    let manifest = Manifest::from_json(&manifest_bytes)?;

    let want_files: HashMap<&str, (u64, &str)> = manifest
        .files
        .iter()
        .map(|(p, size, sha)| (p.as_str(), (*size, sha.as_str())))
        .collect();
    let want_links: HashMap<&str, &str> = manifest
        .links
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let mut seen_files: HashMap<String, ()> = HashMap::new();
    let mut seen_links: HashMap<String, ()> = HashMap::new();
    let mut seen_dirs: HashMap<String, ()> = HashMap::new();
    let mut db_entry: Option<TarEntry> = None;
    for entry in &entries[1..] {
        validate_rel_path(&entry.path)?;
        match entry.typeflag {
            b'5' => {
                if seen_dirs.insert(entry.path.clone(), ()).is_some() {
                    return Err(format!("duplicate entry in archive: {}", entry.path));
                }
            }
            b'0' | 0 => {
                let Some((size, sha)) = want_files.get(entry.path.as_str()) else {
                    return Err(format!(
                        "archive contains a file the manifest does not list: {}",
                        entry.path
                    ));
                };
                if entry.size != *size {
                    return Err(format!(
                        "size mismatch for {}: manifest {size}, archive {}",
                        entry.path, entry.size
                    ));
                }
                let digest = hash_entry(&mut file, entry, None)?;
                if digest != *sha {
                    return Err(format!(
                        "SHA-256 mismatch for {}: the archive is corrupt",
                        entry.path
                    ));
                }
                if seen_files.insert(entry.path.clone(), ()).is_some() {
                    return Err(format!("duplicate entry in archive: {}", entry.path));
                }
                if entry.path == "okuninushi.db" {
                    db_entry = Some(TarEntry {
                        path: entry.path.clone(),
                        typeflag: entry.typeflag,
                        size: entry.size,
                        mode: entry.mode,
                        linkname: String::new(),
                        data_offset: entry.data_offset,
                    });
                }
            }
            b'2' => {
                let Some(target) = want_links.get(entry.path.as_str()) else {
                    return Err(format!(
                        "archive contains a symlink the manifest does not list: {}",
                        entry.path
                    ));
                };
                if entry.linkname != *target {
                    return Err(format!("symlink target mismatch for {}", entry.path));
                }
                if seen_links.insert(entry.path.clone(), ()).is_some() {
                    return Err(format!("duplicate entry in archive: {}", entry.path));
                }
            }
            other => {
                return Err(format!(
                    "unsupported entry type {other} for {}",
                    entry.path
                ));
            }
        }
    }
    if seen_files.len() != want_files.len() {
        let missing: Vec<&str> = want_files
            .keys()
            .filter(|k| !seen_files.contains_key(**k))
            .copied()
            .collect();
        return Err(format!(
            "archive is missing files listed in the manifest: {}",
            missing.join(", ")
        ));
    }
    if seen_links.len() != want_links.len() {
        return Err("archive is missing symlinks listed in the manifest".into());
    }
    // Replay-validate the bundled database on a throwaway copy.
    let db_entry = db_entry.ok_or("archive contains no okuninushi.db")?;
    let tmp = std::env::temp_dir().join(format!(
        "okuninushi-verify-{}-okuninushi.db",
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    let copy_result = (|| -> Result<(), String> {
        let mut out = File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
        hash_entry(&mut file, &db_entry, Some(&mut out))?;
        out.sync_all()
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        Ok(())
    })();
    let result = copy_result.and_then(|()| validate_db_copy(&tmp, db_entry.size));
    let _ = fs::remove_file(&tmp);
    result?;
    Ok(manifest)
}

// ------------------------------------------------------------- restore

fn extract_all(archive: &Path, dest: &Path) -> Result<Vec<TarEntry>, String> {
    let mut file = File::open(archive).map_err(|e| format!("open {}: {e}", archive.display()))?;
    let entries = scan_tar(&mut file)?;
    for entry in &entries[1..] {
        validate_rel_path(&entry.path)?;
        let target = dest.join(&entry.path);
        match entry.typeflag {
            b'5' => {
                fs::create_dir_all(&target)
                    .map_err(|e| format!("create dir {}: {e}", target.display()))?;
            }
            b'0' | 0 => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
                }
                let mut out = File::create(&target)
                    .map_err(|e| format!("create {}: {e}", target.display()))?;
                hash_entry(&mut file, entry, Some(&mut out))?;
                out.sync_all()
                    .map_err(|e| format!("write {}: {e}", target.display()))?;
                drop(out);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = entry.mode & 0o777;
                    if mode != 0 {
                        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
                    }
                }
            }
            b'2' => {
                // Only relative targets that stay inside the tree.
                let t = Path::new(&entry.linkname);
                if t.is_absolute() {
                    return Err(format!(
                        "refusing absolute symlink in archive: {} -> {}",
                        entry.path, entry.linkname
                    ));
                }
                // Walk the target's components relative to the
                // symlink's directory; `..` may not climb above the
                // extraction root.
                let mut level: i64 = entry.path.matches('/').count() as i64;
                for comp in t.components() {
                    use std::path::Component;
                    match comp {
                        Component::ParentDir => level -= 1,
                        Component::Normal(_) => level += 1,
                        Component::CurDir => {}
                        _ => {
                            return Err(format!(
                                "unsafe symlink in archive: {} -> {}",
                                entry.path, entry.linkname
                            ))
                        }
                    }
                    if level < 0 {
                        return Err(format!(
                            "symlink escapes the data directory: {} -> {}",
                            entry.path, entry.linkname
                        ));
                    }
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
                }
                let _ = fs::remove_file(&target);
                #[cfg(unix)]
                std::os::unix::fs::symlink(&entry.linkname, &target)
                    .map_err(|e| format!("symlink {}: {e}", target.display()))?;
                #[cfg(not(unix))]
                return Err("restoring symlinks is not supported on this platform".into());
            }
            other => {
                return Err(format!(
                    "unsupported entry type {other} for {}",
                    entry.path
                ));
            }
        }
    }
    Ok(entries)
}

/// Restore `archive` into `data_dir`. See the module docs for the
/// safety model. Returns a human-readable summary.
pub fn restore_archive(
    archive: &Path,
    data_dir: &Path,
    backup_dir: &Path,
) -> Result<String, String> {
    check_not_running(data_dir, "restore", false)?;
    // 1. Verify everything before touching the data directory.
    let manifest = verify_archive(archive)?;
    // Repository folders present on disk but absent from the
    // archive: the swap below replaces the whole
    // data directory, so they do NOT stay behind in data/repos —
    // they are removed with the replaced tree, and their content is
    // preserved in the pre-restore snapshot. Name them in the
    // summary so the removal is never silent.
    let archived_repos: std::collections::HashSet<String> = manifest
        .files
        .iter()
        .filter_map(|f| f.0.strip_prefix("repos/"))
        .filter_map(|rest| rest.split('/').next())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    let mut extra_repos: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(data_dir.join("repos")) {
        for entry in rd.flatten() {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_dir && !archived_repos.contains(&name) {
                extra_repos.push(name);
            }
        }
    }
    extra_repos.sort();
    let extra_note = if extra_repos.is_empty() {
        String::new()
    } else {
        format!(
            "\nwarning: {} repository folder(s) under data/repos are not in this archive \
             and were removed with the replaced tree (preserved in the pre-restore \
             backup above): {}",
            extra_repos.len(),
            extra_repos.join(", ")
        )
    };
    let parent = data_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let stamp = format!("{}-{}", std::process::id(), now_unix());
    let staging = parent.join(format!(".okuninushi-restore-staging-{stamp}"));
    if staging.exists() {
        fs::remove_dir_all(&staging)
            .map_err(|e| format!("clean {}: {e}", staging.display()))?;
    }
    fs::create_dir_all(&staging).map_err(|e| format!("create {}: {e}", staging.display()))?;
    // 2. Pre-restore snapshot of the current state (if any).
    let mut pre_restore_note = String::new();
    let data_has_content = data_dir
        .read_dir()
        .map(|mut it| it.next().is_some())
        .unwrap_or(false);
    if data_has_content {
        match create_backup(data_dir, backup_dir, "pre-restore", false, true) {
            Ok(path) => {
                pre_restore_note = format!(
                    "pre-restore backup of the previous state: {}",
                    path.display()
                );
            }
            Err(e) => {
                let _ = fs::remove_dir_all(&staging);
                return Err(format!(
                    "could not snapshot the current state before restoring ({e}); \
                     restore aborted, nothing was changed"
                ));
            }
        }
    }
    // 3. Extract into staging and prove the database opens there.
    let staged = (|| -> Result<(), String> {
        extract_all(archive, &staging)?;
        let staged_db = staging.join("okuninushi.db");
        let len = fs::metadata(&staged_db)
            .map_err(|e| format!("stat {}: {e}", staged_db.display()))?
            .len();
        validate_db_copy(&staged_db, len)
    })();
    if let Err(e) = staged {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!(
            "restore aborted during staging ({e}); the data directory was not changed"
        ));
    }
    // 4. Swap: current tree aside, staged tree in, then drop the old.
    let replaced = parent.join(format!(".okuninushi-replaced-{stamp}"));
    let mut moved_aside = false;
    if data_dir.exists() {
        fs::rename(data_dir, &replaced).map_err(|e| {
            let _ = fs::remove_dir_all(&staging);
            format!(
                "could not move the current data directory aside: {e}; restore aborted"
            )
        })?;
        moved_aside = true;
    }
    if let Err(e) = fs::rename(&staging, data_dir) {
        if moved_aside {
            let _ = fs::rename(&replaced, data_dir);
        }
        return Err(format!("could not move the restored tree into place: {e}"));
    }
    if moved_aside {
        if let Err(e) = fs::remove_dir_all(&replaced) {
            eprintln!(
                "okuninushi backup: warning: restored, but the replaced tree at {} could not \
                 be removed ({e}); remove it manually",
                replaced.display()
            );
        }
    }
    // Owner-only permissions on the restored tree: the
    // extraction above preserved archived modes and
    // the staging dir took the process umask, either of which can
    // leave the data directory group/other-readable. Normalise
    // unconditionally; a chmod failure is a loud warning, not a
    // failed restore (the data itself is already in place).
    let perm_note = match enforce_private_permissions(data_dir) {
        Ok(()) => String::new(),
        Err(e) => format!(
            "\nwarning: could not force owner-only permissions on {}: {e}",
            data_dir.display()
        ),
    };
    sync_dir(&parent);
    Ok(format!(
        "restored {} (created {}, okuninushi {}, {} files, {} bytes) into {}\n{}{}{}",
        archive.display(),
        manifest.created_at,
        manifest.okuninushi_version,
        manifest.files.len(),
        manifest.total_bytes(),
        data_dir.display(),
        pre_restore_note,
        extra_note,
        perm_note,
    ))
}

// ---------------------------------------------------------------- list

fn read_manifest_only(archive: &Path) -> Result<Manifest, String> {
    let mut file = File::open(archive).map_err(|e| format!("{e}"))?;
    let entries = scan_tar(&mut file)?;
    let first = entries.first().ok_or("empty archive")?;
    if first.path != MANIFEST_NAME {
        return Err("no manifest".into());
    }
    let mut bytes = vec![0u8; first.size as usize];
    file.seek(SeekFrom::Start(first.data_offset))
        .map_err(|e| format!("{e}"))?;
    file.read_exact(&mut bytes).map_err(|e| format!("{e}"))?;
    Manifest::from_json(&bytes)
}

pub fn list_backups(backup_dir: &Path) -> Result<String, String> {
    let mut rows: Vec<(u64, String)> = Vec::new();
    let rd = match fs::read_dir(backup_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(format!("no backups found in {}", backup_dir.display()));
        }
        Err(e) => return Err(format!("read {}: {e}", backup_dir.display())),
    };
    for entry in rd {
        let entry = entry.map_err(|e| format!("read dir: {e}"))?;
        let name = entry.file_name().into_string().unwrap_or_default();
        if !name.ends_with("_okuninushi_backup.tar") {
            continue;
        }
        let path = entry.path();
        match read_manifest_only(&path) {
            Ok(m) => rows.push((
                m.created_unix,
                format!(
                    "{name}  created {}  okuninushi {}  {}  {} files, {} bytes",
                    m.created_at,
                    m.okuninushi_version,
                    m.kind,
                    m.files.len(),
                    m.total_bytes()
                ),
            )),
            Err(_) => rows.push((0, format!("{name}  (cannot read manifest)"))),
        }
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    if rows.is_empty() {
        return Ok(format!("no backups found in {}", backup_dir.display()));
    }
    let mut out = format!("backups in {}:\n", backup_dir.display());
    for (_, line) in rows {
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

// ----------------------------------------------------------------- CLI

fn default_backup_dir(data_dir: &Path) -> PathBuf {
    match data_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join("backups"),
        _ => PathBuf::from("backups"),
    }
}

fn resolve_backup_dir(flag: &Option<String>, data_dir: &Path) -> PathBuf {
    if let Some(d) = flag {
        return PathBuf::from(d);
    }
    if let Ok(d) = std::env::var("OKUNINUSHI_BACKUP_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    default_backup_dir(data_dir)
}

const USAGE: &str = "\
usage: okuninushi backup <command> [options]

commands:
  create [--backup-dir DIR] [--data-dir DIR] [--allow-running]
      write a backup archive of the data directory
      into DIR (default: OKUNINUSHI_BACKUP_DIR or <data dir>/../backups)
  list [--backup-dir DIR] [--data-dir DIR]
      list backup archives in DIR
  verify <archive>
      check an archive's manifest, file hashes and bundled database
  restore <archive> --yes [--backup-dir DIR] [--data-dir DIR]
      replace the data directory with the archive's contents; the
      current state is snapshotted into a pre-restore archive first

Every command also accepts --help. The data directory comes from
--data-dir when given, else the OKUNINUSHI_DATA_DIR environment
variable, else ./data; the backup directory comes from
--backup-dir, else OKUNINUSHI_BACKUP_DIR, else <data dir>/../backups.
The server must be stopped for create (unless --allow-running) and
for restore. See README.md, \"Backup / restore\".";

struct CliFlags {
    backup_dir: Option<String>,
    data_dir: Option<String>,
    allow_running: bool,
    yes: bool,
    help: bool,
    positional: Vec<String>,
}

fn parse_flags(args: &[String]) -> Result<CliFlags, String> {
    let mut flags = CliFlags {
        backup_dir: None,
        data_dir: None,
        allow_running: false,
        yes: false,
        help: false,
        positional: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--backup-dir" => {
                let v = args
                    .get(i + 1)
                    .ok_or("--backup-dir needs a directory argument")?;
                flags.backup_dir = Some(v.clone());
                i += 2;
            }
            "--data-dir" => {
                let v = args
                    .get(i + 1)
                    .ok_or("--data-dir needs a directory argument")?;
                flags.data_dir = Some(v.clone());
                i += 2;
            }
            "--allow-running" => {
                flags.allow_running = true;
                i += 1;
            }
            "--yes" => {
                flags.yes = true;
                i += 1;
            }
            "--help" | "-h" => {
                flags.help = true;
                i += 1;
            }
            other if other.starts_with("--") => {
                return Err(format!("unknown option: {other}\n{USAGE}"));
            }
            other => {
                flags.positional.push(other.to_string());
                i += 1;
            }
        }
    }
    Ok(flags)
}

pub fn run_cli(args: &[String], config: &Config) -> Result<(), String> {
    let Some(cmd) = args.first() else {
        return Err(USAGE.to_string());
    };
    if matches!(cmd.as_str(), "--help" | "-h" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    let flags = parse_flags(&args[1..])?;
    if flags.help {
        println!("{USAGE}");
        return Ok(());
    }
    // --data-dir wins over the configured (env-derived) data dir, so
    // a restore can be aimed at a scratch directory without touching
    // the environment.
    let data_dir_owned;
    let data_dir = match &flags.data_dir {
        Some(d) => {
            data_dir_owned = PathBuf::from(d);
            &data_dir_owned
        }
        None => &config.data_dir,
    };
    match cmd.as_str() {
        "create" => {
            let dir = resolve_backup_dir(&flags.backup_dir, data_dir);
            let path = create_backup(data_dir, &dir, "full", flags.allow_running, false)?;
            let manifest = read_manifest_only(&path)?;
            println!(
                "created backup: {} ({} files, {} bytes)",
                path.display(),
                manifest.files.len(),
                manifest.total_bytes()
            );
            Ok(())
        }
        "list" => {
            let dir = resolve_backup_dir(&flags.backup_dir, data_dir);
            print!("{}", list_backups(&dir)?);
            Ok(())
        }
        "verify" => {
            let archive = flags
                .positional
                .first()
                .ok_or_else(|| format!("usage: okuninushi backup verify <archive>\n{USAGE}"))?;
            let manifest = verify_archive(Path::new(archive))?;
            println!(
                "OK: {archive} (created {}, okuninushi {}, {} files, {} bytes; \
                 manifest, hashes and database replay all verified)",
                manifest.created_at,
                manifest.okuninushi_version,
                manifest.files.len(),
                manifest.total_bytes()
            );
            Ok(())
        }
        "restore" => {
            let archive = flags
                .positional
                .first()
                .ok_or_else(|| format!("usage: okuninushi backup restore <archive> --yes\n{USAGE}"))?;
            if !flags.yes {
                return Err(
                    "restore replaces the whole data directory; re-run with --yes \
                     if you really mean it"
                        .into(),
                );
            }
            let dir = resolve_backup_dir(&flags.backup_dir, data_dir);
            let summary = restore_archive(Path::new(archive), data_dir, &dir)?;
            println!("{summary}");
            Ok(())
        }
        other => Err(format!("unknown backup command: {other}\n{USAGE}")),
    }
}
