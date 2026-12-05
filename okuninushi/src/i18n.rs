//! Internationalization: UI strings live in external locale files
//! (`locales/ja.yml`, `locales/en.yml`) instead of being hard-coded.
//!
//! File format is a flat YAML subset — one `key: value` pair per line,
//! `#` comments and blank lines are ignored, values may optionally be
//! double-quoted (with `\"`, `\\` and `\n` escapes). The parser is
//! hand-rolled (no serde), matching the rest of the codebase.
//!
//! Lookup order for a key: the requested language, then Japanese,
//! then the key itself (so a missing translation degrades gracefully
//! instead of breaking the page). Values may contain `{name}` style
//! placeholders, substituted by `tf`.
//!
//! Locale directory resolution (first hit wins):
//!   1. `OKUNINUSHI_LOCALES_DIR` environment variable
//!   2. `locales/` next to the executable
//!   3. `locales/` in the current working directory
//! A file found there fully replaces the embedded copy for that
//! language, so editing a file and restarting the server is enough
//! to change UI wording — and a key missing from the file falls back
//! to Japanese, as the lookup order above describes. If no directory
//! is found, the embedded copies are used.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

pub struct Locales {
    by_lang: HashMap<String, HashMap<String, String>>,
}

static LOCALES: OnceLock<Locales> = OnceLock::new();

const EMBEDDED_JA: &str = include_str!("../../locales/ja.yml");
const EMBEDDED_EN: &str = include_str!("../../locales/en.yml");

/// Load locale files (idempotent). Called once from AppState::new.
pub fn init() {
    LOCALES.get_or_init(|| {
        let mut by_lang: HashMap<String, HashMap<String, String>> = HashMap::new();
        by_lang.insert("ja".to_string(), parse(EMBEDDED_JA));
        by_lang.insert("en".to_string(), parse(EMBEDDED_EN));
        if let Some(dir) = resolve_dir() {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().map(|e| e == "yml").unwrap_or(false) {
                        if let (Some(stem), Ok(text)) = (
                            path.file_stem().and_then(|s| s.to_str()),
                            std::fs::read_to_string(&path),
                        ) {
                            // An external file is authoritative for
                            // its language: it replaces the embedded
                            // copy wholesale, so keys missing from it
                            // exercise the Japanese fallback.
                            by_lang.insert(stem.to_string(), parse(&text));
                        }
                    }
                }
            }
            println!("okuninushi: locales loaded from {}", dir.display());
        }
        Locales { by_lang }
    });
}

fn resolve_dir() -> Option<PathBuf> {
    if let Ok(d) = std::env::var("OKUNINUSHI_LOCALES_DIR") {
        let p = PathBuf::from(d);
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("locales");
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    let p = PathBuf::from("locales");
    if p.is_dir() {
        return Some(p);
    }
    None
}

/// Parse the flat `key: value` YAML subset.
fn parse(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let mut value = value.trim().to_string();
        if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
            value = unescape(&value[1..value.len() - 1]);
        }
        map.insert(key.to_string(), value);
    }
    map
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn locales() -> &'static Locales {
    LOCALES.get().expect("i18n::init() must be called first")
}

/// Translate `key` for `lang`, falling back to Japanese, then to the
/// key itself.
pub fn t(lang: &str, key: &str) -> String {
    let all = locales();
    if let Some(map) = all.by_lang.get(lang) {
        if let Some(v) = map.get(key) {
            return v.clone();
        }
    }
    if lang != "ja" {
        if let Some(map) = all.by_lang.get("ja") {
            if let Some(v) = map.get(key) {
                return v.clone();
            }
        }
    }
    key.to_string()
}

/// Translate and substitute `{name}` placeholders. Callers must pass
/// already-escaped values for anything user-supplied.
pub fn tf(lang: &str, key: &str, args: &[(&str, &str)]) -> String {
    let mut s = t(lang, key);
    for (name, value) in args {
        s = s.replace(&format!("{{{name}}}"), value);
    }
    s
}

/// Pick a language for anonymous pages from an Accept-Language header
/// value: "en" when the first/preferred tag starts with "en" and that
/// locale is loaded, otherwise "ja".
pub fn negotiate(accept_language: Option<&str>) -> String {
    let all = locales();
    if let Some(raw) = accept_language {
        for part in raw.split(',') {
            let tag = part.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            if tag.starts_with("en") && all.by_lang.contains_key("en") {
                return "en".to_string();
            }
            if tag.starts_with("ja") {
                return "ja".to_string();
            }
            if !tag.is_empty() && tag != "*" {
                break;
            }
        }
    }
    "ja".to_string()
}

/// Display label for a priority value (1..=4); the value itself is
/// stored as a number, so the label is pure UI text.
pub fn priority(lang: &str, priority: i64) -> String {
    let p = if (1..=4).contains(&priority) { priority } else { 2 };
    t(lang, &format!("priority.{p}"))
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_flat_yaml_subset() {
        let text = "\
# a comment line

app.name: Okuninushi
empty:
url: http://example.com:8080/x
dup: first
dup: second
no-colon-line
: no-key
";
        let map = parse(text);
        assert_eq!(map.get("app.name").map(|s| s.as_str()), Some("Okuninushi"));
        assert_eq!(map.get("empty").map(|s| s.as_str()), Some(""));
        // Only the first ':' separates key and value.
        assert_eq!(
            map.get("url").map(|s| s.as_str()),
            Some("http://example.com:8080/x")
        );
        // Later definitions win; malformed lines are skipped.
        assert_eq!(map.get("dup").map(|s| s.as_str()), Some("second"));
        assert_eq!(map.len(), 4);
    }

    #[test]
    fn parse_quoted_values_with_escapes() {
        let map = parse("k: \"a\\nb \\\"q\\\" \\\\ end\"");
        assert_eq!(map.get("k").map(|s| s.as_str()), Some("a\nb \"q\" \\ end"));
        // Unquoted values are taken literally (no escape processing).
        let map = parse("k: a\\nb");
        assert_eq!(map.get("k").map(|s| s.as_str()), Some("a\\nb"));
    }

    #[test]
    fn unescape_keeps_unknown_escapes() {
        assert_eq!(unescape("a\\tb"), "a\\tb");
        assert_eq!(unescape("trail\\"), "trail\\");
        assert_eq!(unescape("plain"), "plain");
    }

    #[test]
    fn negotiate_prefers_first_supported_tag() {
        init();
        assert_eq!(negotiate(Some("en-US,en;q=0.9")), "en");
        assert_eq!(negotiate(Some("ja-JP")), "ja");
        assert_eq!(negotiate(Some("fr-FR,fr;q=0.9")), "ja");
        assert_eq!(negotiate(Some("*, en;q=0.5")), "en");
        assert_eq!(negotiate(Some("")), "ja");
        assert_eq!(negotiate(None), "ja");
    }

    #[test]
    fn lookup_falls_back_to_japanese_then_key() {
        init();
        // Existing key resolves in both languages.
        assert_eq!(t("ja", "priority.2"), "中");
        assert!(!t("en", "priority.2").is_empty());
        // Unknown keys degrade to the key itself instead of failing.
        assert_eq!(t("en", "no.such.key"), "no.such.key");
        assert_eq!(t("fr", "no.such.key"), "no.such.key");
    }

    #[test]
    fn priority_labels_clamp_out_of_range() {
        init();
        assert_eq!(priority("ja", 2), "中");
        assert_eq!(priority("ja", 99), "中");
        assert_eq!(priority("ja", 0), "中");
    }

    #[test]
    fn embedded_locale_key_sets_match() {
        // The shipped ja/en files must define the same keys; a missing
        // key silently falls back to Japanese, which hides gaps.
        // (tests/i18n_check.py checks the files on disk the same way.)
        let ja = parse(EMBEDDED_JA);
        let en = parse(EMBEDDED_EN);
        let only_ja: Vec<&String> = ja.keys().filter(|k| !en.contains_key(*k)).collect();
        let only_en: Vec<&String> = en.keys().filter(|k| !ja.contains_key(*k)).collect();
        assert!(only_ja.is_empty(), "keys missing from en.yml: {only_ja:?}");
        assert!(only_en.is_empty(), "keys missing from ja.yml: {only_en:?}");
    }
}
