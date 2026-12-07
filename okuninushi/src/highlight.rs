//! Minimal server-side syntax highlighting for the blob view.
//!
//! The blob page renders one table row per line (line comments
//! anchor per line), so the highlighter emits HTML per line while
//! carrying scanner state — block comments and multi-line
//! strings — across lines. Languages are chosen by file
//! extension; anything unknown renders plain. Token classes are
//! `tok-kw` (keyword), `tok-str` (string), `tok-com` (comment)
//! and `tok-num` (number), coloured through the shared `--tok-*`
//! custom properties so every bundled theme follows. This is a
//! readability aid, not a parser: heuristics are deliberately
//! simple and always escape the underlying text.

/// Highlight `text` (the whole file) into one HTML string per
/// line. Files over 512 KB are returned escaped but unhighlighted.
pub fn highlight_lines(path: &str, text: &str) -> Vec<String> {
    let lang = Lang::for_path(path);
    if matches!(lang, Lang::Plain) || text.len() > 512 * 1024 {
        return text.lines().map(escape).collect();
    }
    let mut sc = Scanner {
        lang,
        state: State::Normal,
        fresh: false,
    };
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        out.push(sc.scan_line(line));
    }
    out
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Lang {
    /// // and /* */ comments, 'x' "x" `x` strings.
    CLike,
    /// # comments, 'x' "x" and (for Python) triple-quoted strings.
    Hash,
    Json,
    Plain,
}

impl Lang {
    fn for_path(path: &str) -> Lang {
        let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        match ext.as_str() {
            "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "java" | "js" | "ts"
            | "jsx" | "tsx" | "go" | "cs" | "php" | "swift" | "kt" => Lang::CLike,
            "py" | "sh" | "bash" | "zsh" | "rb" | "pl" | "toml" => Lang::Hash,
            "json" => Lang::Json,
            _ => Lang::Plain,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Normal,
    BlockComment,
    Str(char),
    TripleStr(char),
}

struct Scanner {
    lang: Lang,
    state: State,
    /// True when a Str / TripleStr state was just entered from
    /// Normal and the cursor still sits on the opening delimiter
    /// (the scan must step over it, or it would "close" the
    /// string immediately). Continuation lines clear it.
    fresh: bool,
}

impl Scanner {
    fn scan_line(&mut self, line: &str) -> String {
        let chars: Vec<char> = line.chars().collect();
        let mut out = String::new();
        let mut plain = String::new();
        let mut i = 0usize;
        let flush_plain = |plain: &mut String, out: &mut String| {
            if !plain.is_empty() {
                out.push_str(&escape(plain));
                plain.clear();
            }
        };
        let span = |out: &mut String, class: &str, text: &str| {
            out.push_str(&format!("<span class=\"{class}\">{}</span>", escape(text)));
        };
        while i < chars.len() {
            match self.state {
                State::BlockComment => {
                    let start = i;
                    while i < chars.len() {
                        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                            i += 2;
                            self.state = State::Normal;
                            break;
                        }
                        i += 1;
                    }
                    let text: String = chars[start..i].iter().collect();
                    span(&mut out, "tok-com", &text);
                }
                State::Str(q) => {
                    let start = i;
                    if self.fresh {
                        self.fresh = false;
                        i = (i + 1).min(chars.len());
                    }
                    while i < chars.len() {
                        if chars[i] == '\\' {
                            i = (i + 2).min(chars.len());
                            continue;
                        }
                        if chars[i] == q {
                            i += 1;
                            self.state = State::Normal;
                            break;
                        }
                        i += 1;
                    }
                    if i >= chars.len() && self.state == State::Str(q) {
                        // Unterminated at EOL: strings do not carry
                        // over (except template literals, close
                        // enough for a readability aid).
                        self.state = State::Normal;
                    }
                    let text: String = chars[start..i].iter().collect();
                    span(&mut out, "tok-str", &text);
                }
                State::TripleStr(q) => {
                    let start = i;
                    if self.fresh {
                        self.fresh = false;
                        i = (i + 3).min(chars.len());
                    }
                    while i < chars.len() {
                        if chars[i] == q
                            && i + 2 < chars.len()
                            && chars[i + 1] == q
                            && chars[i + 2] == q
                        {
                            i += 3;
                            self.state = State::Normal;
                            break;
                        }
                        i += 1;
                    }
                    let text: String = chars[start..i].iter().collect();
                    span(&mut out, "tok-str", &text);
                }
                State::Normal => {
                    let c = chars[i];
                    // Comments.
                    if self.lang == Lang::CLike && c == '/' && i + 1 < chars.len() {
                        if chars[i + 1] == '/' {
                            flush_plain(&mut plain, &mut out);
                            let text: String = chars[i..].iter().collect();
                            span(&mut out, "tok-com", &text);
                            i = chars.len();
                            continue;
                        }
                        if chars[i + 1] == '*' {
                            flush_plain(&mut plain, &mut out);
                            self.state = State::BlockComment;
                            continue;
                        }
                    }
                    if self.lang == Lang::Hash && c == '#' {
                        flush_plain(&mut plain, &mut out);
                        let text: String = chars[i..].iter().collect();
                        span(&mut out, "tok-com", &text);
                        i = chars.len();
                        continue;
                    }
                    // Strings.
                    if c == '"' || c == '\'' || (c == '`' && self.lang == Lang::CLike) {
                        // Python triple-quoted strings.
                        if self.lang == Lang::Hash
                            && i + 2 < chars.len()
                            && chars[i + 1] == c
                            && chars[i + 2] == c
                            && (c == '"' || c == '\'')
                        {
                            flush_plain(&mut plain, &mut out);
                            self.state = State::TripleStr(c);
                            self.fresh = true;
                            continue;
                        }
                        // Rust/JS char-vs-quote heuristic: a lone
                        // quote that never closes on this line is
                        // plain text (lifetimes, apostrophes).
                        if c == '\'' && !closes_on_line(&chars, i, '\'') {
                            plain.push(c);
                            i += 1;
                            continue;
                        }
                        flush_plain(&mut plain, &mut out);
                        self.state = State::Str(c);
                        self.fresh = true;
                        continue;
                    }
                    // Numbers.
                    if c.is_ascii_digit()
                        && (i == 0 || !is_ident(chars[i - 1]))
                    {
                        let start = i;
                        while i < chars.len()
                            && (chars[i].is_ascii_alphanumeric()
                                || chars[i] == '.'
                                || chars[i] == '_')
                        {
                            i += 1;
                        }
                        flush_plain(&mut plain, &mut out);
                        let text: String = chars[start..i].iter().collect();
                        span(&mut out, "tok-num", &text);
                        continue;
                    }
                    // Identifiers / keywords.
                    if is_ident_start(c) {
                        let start = i;
                        while i < chars.len() && is_ident(chars[i]) {
                            i += 1;
                        }
                        let word: String = chars[start..i].iter().collect();
                        if self.is_keyword(&word) {
                            flush_plain(&mut plain, &mut out);
                            span(&mut out, "tok-kw", &word);
                        } else {
                            plain.push_str(&word);
                        }
                        continue;
                    }
                    plain.push(c);
                    i += 1;
                }
            }
        }
        flush_plain(&mut plain, &mut out);
        out
    }

    fn is_keyword(&self, word: &str) -> bool {
        // The extension is not stored per-scanner; keyword sets
        // are merged conservatively: a word highlighted as a
        // keyword in ANY supported language reads fine in the
        // others for a lightweight highlighter. (Rust `fn`, Go
        // `func`, Python `def` never collide with identifiers in
        // practice in these codebases' common cases.)
        const ALL: &[&str] = &[
            "abstract", "and", "as", "assert", "async", "await", "break",
            "case", "catch", "chan", "class", "const", "continue", "crate",
            "def", "default", "defer", "del", "delete", "do", "dyn", "elif",
            "else", "enum", "except", "export", "extends", "extern", "fallthrough",
            "false", "False", "final", "finally", "fn", "for", "from", "func",
            "function", "global", "go", "goto", "if", "implements", "impl",
            "import", "in", "instanceof", "interface", "is", "lambda", "let",
            "loop", "map", "match", "mod", "move", "mut", "new", "None",
            "nonlocal", "not", "null", "of", "or", "package", "pass", "private",
            "protected", "pub", "public", "raise", "range", "ref", "return",
            "select", "self", "Self", "static", "struct", "super", "switch",
            "this", "throw", "trait", "True", "true", "try", "type", "typeof",
            "undefined", "unsafe", "use", "var", "void", "where", "while",
            "with", "yield",
        ];
        ALL.contains(&word)
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn closes_on_line(chars: &[char], start: usize, q: char) -> bool {
    let mut i = start + 1;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == q {
            return true;
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::highlight_lines;

    #[test]
    fn rust_keywords_strings_comments() {
        let out = highlight_lines("a.rs", "let x = \"hi\"; // note");
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("<span class=\"tok-kw\">let</span>"), "{}", out[0]);
        assert!(out[0].contains("<span class=\"tok-str\">&quot;hi&quot;</span>"), "{}", out[0]);
        assert!(out[0].contains("<span class=\"tok-com\">// note</span>"), "{}", out[0]);
    }

    #[test]
    fn block_comment_carries_across_lines() {
        let out = highlight_lines("a.c", "int a; /* start\nmiddle\nend */ int b;");
        assert!(out[0].contains("tok-com"), "{}", out[0]);
        assert!(out[1].contains("<span class=\"tok-com\">middle</span>"), "{}", out[1]);
        assert!(out[2].contains("tok-com"), "{}", out[2]);
        assert!(out[2].contains("int b;"), "{}", out[2]);
    }

    #[test]
    fn python_triple_string_and_comment() {
        let out = highlight_lines("a.py", "s = \"\"\"one\ntwo\"\"\"  # c");
        assert!(out[0].contains("tok-str"), "{}", out[0]);
        assert!(out[1].contains("tok-str"), "{}", out[1]);
        assert!(out[1].contains("tok-com"), "{}", out[1]);
    }

    #[test]
    fn html_is_escaped_and_unknown_ext_is_plain() {
        let out = highlight_lines("a.txt", "a < b && c");
        assert_eq!(out[0], "a &lt; b &amp;&amp; c");
        let out = highlight_lines("a.rs", "if a < b { return; }");
        assert!(out[0].contains("&lt;"), "{}", out[0]);
    }

    #[test]
    fn numbers_and_json_literals() {
        let out = highlight_lines("a.json", "{\"n\": 42, \"ok\": true}");
        assert!(out[0].contains("<span class=\"tok-num\">42</span>"), "{}", out[0]);
        assert!(out[0].contains("<span class=\"tok-kw\">true</span>"), "{}", out[0]);
    }
}
