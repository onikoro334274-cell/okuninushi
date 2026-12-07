//! A tiny, safe Markdown subset renderer for issue descriptions and
//! comments: headings, paragraphs, unordered/ordered lists, fenced code
//! blocks, inline code, bold, images and http(s) or root-relative
//! links. All input is HTML-escaped
//! first, so raw HTML in the source can never reach the page.
//!
//! With a `LinkCtx` the renderer also resolves Redmine-style
//! cross references: `[[Wikiページ名]]`, `#<issue number>` and, on wiki
//! pages, `![[attachment name]]` embeds.

use std::collections::{HashMap, HashSet};

use crate::web::{esc, url_encode};

/// Context for cross-reference resolution inside a project.
pub struct LinkCtx {
    pub project_key: String,
    /// Titles of wiki pages that exist in the project.
    pub wiki_titles: HashSet<String>,
    /// Issue numbers that exist in the project.
    pub issue_numbers: HashSet<i64>,
    /// Title of the wiki page being rendered (attachment URL base).
    pub page_title: Option<String>,
    /// orig file name -> (attachment id, is image) for the current page.
    pub attachments: HashMap<String, (i64, bool)>,
}

/// Render inline markup for one already-HTML-escaped segment, except code
/// spans which are extracted before escaping so their contents stay raw.
fn render_inline(raw: &str, ctx: Option<&LinkCtx>) -> String {
    let mut out = String::new();
    // Split on backticks: odd segments are code spans.
    for (i, segment) in raw.split('`').enumerate() {
        if i % 2 == 1 {
            out.push_str(&format!("<code>{}</code>", esc(segment)));
        } else if let Some(ctx) = ctx {
            out.push_str(&render_inline_linked(&esc(segment), ctx));
        } else {
            out.push_str(&render_inline_text(&esc(segment)));
        }
    }
    out
}

/// Whether an (already escaped) link or image target may be rendered:
/// http(s) URLs and root-relative URLs (`/…`, but not the
/// protocol-relative `//…`) only, with no quote or space that could
/// break out of the attribute. Everything else (`javascript:`,
/// `data:`, plain relative paths, …) stays literal text.
fn allowed_url(url: &str) -> bool {
    (url.starts_with("http://")
        || url.starts_with("https://")
        || (url.starts_with('/') && !url.starts_with("//")))
        && !url.contains('"')
        && !url.contains(' ')
}

/// Undo the entities `esc` produces (for looking up link targets, whose
/// raw form is what the context maps are keyed by).
fn unescape_html(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Single-pass inline renderer used when a LinkCtx is present: handles
/// `![[attachment]]`, `[[Wiki title]]`, `#123`, `**bold**` and
/// `[text](url)` without ever re-scanning generated HTML.
fn render_inline_linked(escaped: &str, ctx: &LinkCtx) -> String {
    let s = escaped;
    let bytes = s.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        // ![[attachment name]] — embed or link a page attachment.
        if s[i..].starts_with("![[") {
            if let Some(end) = s[i + 3..].find("]]") {
                let name = &s[i + 3..i + 3 + end];
                let raw_name = unescape_html(name);
                if let (Some((att_id, is_image)), Some(page)) =
                    (ctx.attachments.get(&raw_name), &ctx.page_title)
                {
                    let url = format!(
                        "/{}/wiki/{}/attachments/{}",
                        ctx.project_key,
                        url_encode(page, false),
                        att_id
                    );
                    if *is_image {
                        out.push_str(&format!("<img src=\"{}\" alt=\"{}\">", url, name));
                    } else {
                        out.push_str(&format!("<a href=\"{}\">{}</a>", url, name));
                    }
                    i = i + 3 + end + 2;
                    continue;
                }
                // Not an attachment of this page: keep the source
                // literal instead of falling through to the [[wiki]]
                // branch (which would render a bogus "missing page"
                // link with a stray '!').
                out.push_str(&s[i..i + 3 + end + 2]);
                i = i + 3 + end + 2;
                continue;
            }
        }
        // [[Wiki title]]
        if s[i..].starts_with("[[") {
            if let Some(end) = s[i + 2..].find("]]") {
                let title = &s[i + 2..i + 2 + end];
                let raw_title = unescape_html(title);
                let enc = url_encode(&raw_title, false);
                if ctx.wiki_titles.contains(&raw_title) {
                    out.push_str(&format!(
                        "<a href=\"/{}/wiki/{}\">{}</a>",
                        ctx.project_key, enc, title
                    ));
                } else {
                    out.push_str(&format!(
                        "<a class=\"missing\" href=\"/{}/wiki/new?title={}\">{}</a>",
                        ctx.project_key, enc, title
                    ));
                }
                i = i + 2 + end + 2;
                continue;
            }
        }
        // #<issue number> at a word boundary.
        if bytes[i] == b'#' {
            let boundary = i == 0 || {
                let prev = s[..i].chars().last().unwrap();
                prev.is_whitespace() || prev == '(' || prev == '（'
            };
            if boundary {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > i + 1 {
                    if let Ok(n) = s[i + 1..j].parse::<i64>() {
                        if ctx.issue_numbers.contains(&n) {
                            out.push_str(&format!(
                                "<a href=\"/{}/issues/{}\">#{}</a>",
                                ctx.project_key, n, n
                            ));
                            i = j;
                            continue;
                        }
                    }
                }
            }
        }
        // **bold**
        if s[i..].starts_with("**") {
            if let Some(end) = s[i + 2..].find("**") {
                let inner = &s[i + 2..i + 2 + end];
                if !inner.is_empty() {
                    out.push_str("<strong>");
                    out.push_str(inner);
                    out.push_str("</strong>");
                    i = i + 2 + end + 2;
                    continue;
                }
            }
        }
        // ![alt](url) — an image, unless the target is not an
        // allowed URL. `![[` was handled above as an attachment
        // embed and never reaches this branch.
        if bytes[i] == b'!' && s[i..].starts_with("![") && !s[i..].starts_with("![[") {
            if let Some(close_bracket) = s[i + 1..].find("](") {
                let text_end = i + 1 + close_bracket;
                if let Some(close_paren) = s[text_end + 2..].find(')') {
                    let url = &s[text_end + 2..text_end + 2 + close_paren];
                    let alt = &s[i + 2..text_end];
                    if allowed_url(url) {
                        out.push_str(&format!("<img src=\"{}\" alt=\"{}\">", url, alt));
                        i = text_end + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        // [text](https://...) or [text](/root-relative)
        if bytes[i] == b'[' {
            if let Some(close_bracket) = s[i..].find("](") {
                let text_end = i + close_bracket;
                if let Some(close_paren) = s[text_end + 2..].find(')') {
                    let url = &s[text_end + 2..text_end + 2 + close_paren];
                    let text = &s[i + 1..text_end];
                    if allowed_url(url) {
                        out.push_str(&format!("<a href=\"{}\">{}</a>", url, text));
                        i = text_end + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn render_inline_text(escaped: &str) -> String {
    // Bold first, then links (both operate on the escaped text; the
    // characters they look for survive escaping).
    let bolded = replace_bold(escaped);
    replace_links(&bolded)
}

fn replace_bold(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    loop {
        match rest.find("**") {
            None => {
                out.push_str(rest);
                break;
            }
            Some(start) => match rest[start + 2..].find("**") {
                Some(end_rel) => {
                    let inner = &rest[start + 2..start + 2 + end_rel];
                    if inner.is_empty() {
                        out.push_str(&rest[..start + 2]);
                        rest = &rest[start + 2..];
                    } else {
                        out.push_str(&rest[..start]);
                        out.push_str("<strong>");
                        out.push_str(inner);
                        out.push_str("</strong>");
                        rest = &rest[start + 2 + end_rel + 2..];
                    }
                }
                None => {
                    out.push_str(rest);
                    break;
                }
            },
        }
    }
    out
}

fn replace_links(s: &str) -> String {
    let mut out = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // ![alt](url) — an image, unless the target is not an
        // allowed URL. `![[` is not an image in this syntax and
        // stays literal.
        if bytes[i] == b'!' && s[i..].starts_with("![") && !s[i..].starts_with("![[") {
            if let Some(close_bracket) = s[i + 1..].find("](") {
                let text_end = i + 1 + close_bracket;
                if let Some(close_paren) = s[text_end + 2..].find(')') {
                    let url = &s[text_end + 2..text_end + 2 + close_paren];
                    let alt = &s[i + 2..text_end];
                    if allowed_url(url) {
                        out.push_str(&format!("<img src=\"{}\" alt=\"{}\">", url, alt));
                        i = text_end + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        if bytes[i] == b'[' {
            if let Some(close_bracket) = s[i..].find("](") {
                let text_end = i + close_bracket;
                if let Some(close_paren) = s[text_end + 2..].find(')') {
                    let url = &s[text_end + 2..text_end + 2 + close_paren];
                    let text = &s[i + 1..text_end];
                    if allowed_url(url) {
                        out.push_str(&format!("<a href=\"{}\">{}</a>", url, text));
                        i = text_end + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        // Copy one UTF-8 character.
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

enum ListKind {
    Ul,
    Ol,
}

/// Plain rendering (issue text without a project context).
pub fn render_markdown(src: &str) -> String {
    render_impl(src, None, false)
}

/// Rendering with cross-reference resolution (no heading anchors).
pub fn render_markdown_linked(src: &str, ctx: &LinkCtx) -> String {
    render_impl(src, Some(ctx), false)
}

/// Rendering for wiki pages: cross references plus `id="h-N"` anchors
/// on headings, matching the numbering of `heading_list`.
pub fn render_markdown_page(src: &str, ctx: &LinkCtx) -> String {
    render_impl(src, Some(ctx), true)
}

/// (level 1..=3, raw heading text) in document order, skipping fenced
/// code blocks — the same detection the renderer uses, so anchor
/// numbers line up with `render_markdown_page`.
pub fn heading_list(src: &str) -> Vec<(u8, String)> {
    let mut out = Vec::new();
    let mut in_code = false;
    for line in src.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        let t = trimmed.trim();
        if let Some(rest) = t.strip_prefix("### ") {
            out.push((3, rest.trim().to_string()));
        } else if let Some(rest) = t.strip_prefix("## ") {
            out.push((2, rest.trim().to_string()));
        } else if let Some(rest) = t.strip_prefix("# ") {
            out.push((1, rest.trim().to_string()));
        }
    }
    out
}

fn render_impl(src: &str, ctx: Option<&LinkCtx>, heading_ids: bool) -> String {
    let mut out = String::new();
    let mut in_code = false;
    let mut code_buf = String::new();
    let mut list: Option<ListKind> = None;
    let mut para: Vec<String> = Vec::new();
    let mut heading_no = 0usize;

    let close_list = |out: &mut String, list: &mut Option<ListKind>| {
        match list.take() {
            Some(ListKind::Ul) => out.push_str("</ul>"),
            Some(ListKind::Ol) => out.push_str("</ol>"),
            None => {}
        }
    };
    let flush_para = |out: &mut String, para: &mut Vec<String>| {
        if !para.is_empty() {
            out.push_str("<p>");
            out.push_str(&para.join("<br>"));
            out.push_str("</p>");
            para.clear();
        }
    };

    let lines: Vec<&str> = src.lines().collect();
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        idx += 1;
        let trimmed = line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            if in_code {
                out.push_str(&format!("<pre><code>{}</code></pre>", esc(&code_buf)));
                code_buf.clear();
                in_code = false;
            } else {
                flush_para(&mut out, &mut para);
                close_list(&mut out, &mut list);
                in_code = true;
            }
            continue;
        }
        if in_code {
            code_buf.push_str(line);
            code_buf.push('\n');
            continue;
        }
        let t = trimmed.trim();
        if t.is_empty() {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            continue;
        }
        if let Some(rest) = t.strip_prefix("### ") {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            heading_no += 1;
            let id = if heading_ids {
                format!(" id=\"h-{}\"", heading_no)
            } else {
                String::new()
            };
            out.push_str(&format!("<h5{}>{}</h5>", id, render_inline(rest, ctx)));
            continue;
        }
        if let Some(rest) = t.strip_prefix("## ") {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            heading_no += 1;
            let id = if heading_ids {
                format!(" id=\"h-{}\"", heading_no)
            } else {
                String::new()
            };
            out.push_str(&format!("<h4{}>{}</h4>", id, render_inline(rest, ctx)));
            continue;
        }
        if let Some(rest) = t.strip_prefix("# ") {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            heading_no += 1;
            let id = if heading_ids {
                format!(" id=\"h-{}\"", heading_no)
            } else {
                String::new()
            };
            out.push_str(&format!("<h3{}>{}</h3>", id, render_inline(rest, ctx)));
            continue;
        }
        if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            flush_para(&mut out, &mut para);
            if !matches!(list, Some(ListKind::Ul)) {
                close_list(&mut out, &mut list);
                out.push_str("<ul>");
                list = Some(ListKind::Ul);
            }
            out.push_str(&format!("<li>{}</li>", render_inline(rest, ctx)));
            continue;
        }
        if let Some(rest) = ordered_item(t) {
            flush_para(&mut out, &mut para);
            if !matches!(list, Some(ListKind::Ol)) {
                close_list(&mut out, &mut list);
                out.push_str("<ol>");
                list = Some(ListKind::Ol);
            }
            out.push_str(&format!("<li>{}</li>", render_inline(rest, ctx)));
            continue;
        }
        // GFM table: a line containing '|' directly followed by a
        // delimiter row (`---`, `:--`, `--:`, `:-:` cells). The
        // table interrupts a paragraph, as on GitHub.
        if t.contains('|') {
            if let Some((html, consumed)) = parse_table(&lines, idx - 1, ctx) {
                flush_para(&mut out, &mut para);
                close_list(&mut out, &mut list);
                out.push_str(&html);
                idx += consumed - 1;
                continue;
            }
        }
        close_list(&mut out, &mut list);
        para.push(render_inline(t, ctx));
    }
    if in_code {
        out.push_str(&format!("<pre><code>{}</code></pre>", esc(&code_buf)));
    }
    flush_para(&mut out, &mut para);
    close_list(&mut out, &mut list);
    out
}

/// "1. text" / "12. text" -> Some("text")
fn ordered_item(t: &str) -> Option<&str> {
    let dot = t.find(". ")?;
    let (num, rest) = t.split_at(dot);
    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
        Some(&rest[2..])
    } else {
        None
    }
}

// ---------------------------------------------------------------- GFM tables

/// Split one table row into cell texts. One leading and one
/// trailing decorative pipe are dropped; `\|` is a literal pipe and
/// pipes inside `code spans` do not delimit. Cell texts are
/// trimmed, as in GFM.
fn split_cells(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.trim().chars().collect();
    let mut start = 0usize;
    let mut end = chars.len();
    if start < end && chars[start] == '|' {
        start += 1;
    }
    if end > start && chars[end - 1] == '|' && (end < 2 || chars[end - 2] != '\\') {
        end -= 1;
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_code = false;
    let mut i = start;
    while i < end {
        let c = chars[i];
        if c == '\\' && i + 1 < end && chars[i + 1] == '|' {
            cur.push('|');
            i += 2;
            continue;
        }
        if c == '`' {
            in_code = !in_code;
            cur.push(c);
            i += 1;
            continue;
        }
        if c == '|' && !in_code {
            cells.push(cur.trim().to_string());
            cur = String::new();
            i += 1;
            continue;
        }
        cur.push(c);
        i += 1;
    }
    cells.push(cur.trim().to_string());
    cells
}

/// One delimiter cell (`---`, `:---`, `---:`, `:---:`) -> alignment
/// class suffix; None when the cell is not a valid delimiter.
fn delimiter_align(cell: &str) -> Option<Option<&'static str>> {
    let c = cell.trim();
    let left = c.starts_with(':');
    let right = c.ends_with(':');
    let core = c.trim_matches(':');
    if core.is_empty() || !core.chars().all(|ch| ch == '-') {
        return None;
    }
    Some(match (left, right) {
        (true, true) => Some("ta-center"),
        (false, true) => Some("ta-right"),
        (true, false) => Some("ta-left"),
        (false, false) => None,
    })
}

/// Try to parse a GFM table starting at `lines[start]` (the header
/// row): the next line must be a delimiter row with the same number
/// of cells, and the following non-blank lines containing '|' are
/// the body rows. Returns the rendered HTML and the number of
/// source lines consumed, or None when this is not a table (the
/// caller then treats the header line as plain paragraph text).
fn parse_table(
    lines: &[&str],
    start: usize,
    ctx: Option<&LinkCtx>,
) -> Option<(String, usize)> {
    let delim_line = lines.get(start + 1)?;
    if !delim_line.contains('-') {
        return None;
    }
    let header = split_cells(lines[start]);
    let delims = split_cells(delim_line);
    if header.len() != delims.len() || header.is_empty() {
        return None;
    }
    let mut aligns: Vec<Option<&'static str>> = Vec::new();
    for d in &delims {
        aligns.push(delimiter_align(d)?);
    }
    let cols = header.len();
    let cell = |tag: &str, align: Option<&str>, text: &str| -> String {
        let class = align.map(|a| format!(" class=\"{a}\"")).unwrap_or_default();
        format!("<{tag}{class}>{}</{tag}>", render_inline(text, ctx))
    };
    let mut html = String::from("<div class=\"tbl-wrap\"><table class=\"md-table\"><thead><tr>");
    for (i, h) in header.iter().enumerate() {
        html.push_str(&cell("th", aligns[i], h));
    }
    html.push_str("</tr></thead><tbody>");
    let mut consumed = 2usize;
    let mut row_idx = start + 2;
    while row_idx < lines.len() {
        let t = lines[row_idx].trim();
        if t.is_empty() || !t.contains('|') {
            break;
        }
        let mut cells = split_cells(lines[row_idx]);
        cells.resize(cols, String::new());
        html.push_str("<tr>");
        for (i, c) in cells.iter().enumerate() {
            html.push_str(&cell("td", aligns[i], c));
        }
        html.push_str("</tr>");
        consumed += 1;
        row_idx += 1;
    }
    html.push_str("</tbody></table></div>");
    Some((html, consumed))
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> LinkCtx {
        LinkCtx {
            project_key: "demo".to_string(),
            wiki_titles: HashSet::from(["Home".to_string()]),
            issue_numbers: HashSet::from([3]),
            page_title: Some("Home".to_string()),
            attachments: HashMap::from([
                ("img.png".to_string(), (7, true)),
                ("doc.pdf".to_string(), (8, false)),
            ]),
        }
    }

    #[test]
    fn raw_html_is_escaped() {
        let out = render_markdown("<script>alert(1)</script>");
        assert!(out.contains("&lt;script&gt;"), "out: {out}");
        assert!(!out.contains("<script>"), "out: {out}");
    }

    #[test]
    fn headings_map_to_h3_h4_h5() {
        assert_eq!(render_markdown("# Title"), "<h3>Title</h3>");
        assert_eq!(render_markdown("## Sub"), "<h4>Sub</h4>");
        assert_eq!(render_markdown("### Deep"), "<h5>Deep</h5>");
    }

    #[test]
    fn paragraph_lines_join_with_br() {
        assert_eq!(render_markdown("one\ntwo"), "<p>one<br>two</p>");
        assert_eq!(render_markdown("one\n\ntwo"), "<p>one</p><p>two</p>");
    }

    #[test]
    fn bold_code_and_links() {
        assert_eq!(render_markdown("**太字**"), "<p><strong>太字</strong></p>");
        assert_eq!(
            render_markdown("use `a<b` here"),
            "<p>use <code>a&lt;b</code> here</p>"
        );
        assert_eq!(
            render_markdown("[例](https://example.com)"),
            "<p><a href=\"https://example.com\">例</a></p>"
        );
    }

    #[test]
    fn non_http_links_are_not_linked() {
        let out = render_markdown("[x](javascript:alert(1))");
        assert!(!out.contains("href=\"javascript:"), "out: {out}");
        // Plain relative paths and protocol-relative URLs are
        // not linked either; only root-relative ones are.
        let out = render_markdown("[x](relative/path)");
        assert!(!out.contains("<a href"), "out: {out}");
        let out = render_markdown("[x](//example.com/path)");
        assert!(!out.contains("<a href"), "out: {out}");
    }

    #[test]
    fn root_relative_links_are_linked() {
        assert_eq!(
            render_markdown("[x](/relative/path)"),
            "<p><a href=\"/relative/path\">x</a></p>"
        );
        let out = render_markdown_linked("[x](/demo/tree)", &ctx());
        assert!(out.contains("<a href=\"/demo/tree\">x</a>"), "out: {out}");
        // Protocol-relative stays unlinked in the linked path too.
        let out = render_markdown_linked("[x](//example.com/path)", &ctx());
        assert!(!out.contains("<a href"), "out: {out}");
    }

    #[test]
    fn images_render_for_allowed_urls() {
        assert_eq!(
            render_markdown("![alt](https://example.com/a.png)"),
            "<p><img src=\"https://example.com/a.png\" alt=\"alt\"></p>"
        );
        assert_eq!(
            render_markdown("![alt](/img/a.png)"),
            "<p><img src=\"/img/a.png\" alt=\"alt\"></p>"
        );
        let out = render_markdown_linked("![alt](/img/a.png)", &ctx());
        assert!(out.contains("<img src=\"/img/a.png\" alt=\"alt\">"), "out: {out}");
        let out = render_markdown_linked("![alt](https://example.com/a.png)", &ctx());
        assert!(
            out.contains("<img src=\"https://example.com/a.png\" alt=\"alt\">"),
            "out: {out}"
        );
    }

    #[test]
    fn dangerous_urls_are_not_links_or_images() {
        for src in [
            "[x](javascript:alert(1))",
            "![x](javascript:alert(1))",
            "[x](data:text/html;base64,AAAA)",
            "![x](data:image/png;base64,AAAA)",
            "![x](//example.com/a.png)",
        ] {
            let out = render_markdown(src);
            assert!(!out.contains("<a href"), "src: {src} out: {out}");
            assert!(!out.contains("<img"), "src: {src} out: {out}");
            let out = render_markdown_linked(src, &ctx());
            assert!(!out.contains("<a href"), "src: {src} out: {out}");
            assert!(!out.contains("<img"), "src: {src} out: {out}");
        }
    }

    #[test]
    fn attachment_embed_syntax_is_not_an_image_link() {
        // `![[name]]` keeps resolving as a wiki attachment embed
        // in the linked path and stays literal in the plain path.
        let out = render_markdown_linked("![[img.png]]", &ctx());
        assert!(
            out.contains("<img src=\"/demo/wiki/Home/attachments/7\" alt=\"img.png\">"),
            "out: {out}"
        );
        let out = render_markdown("![[img.png]]");
        assert!(out.contains("![[img.png]]"), "out: {out}");
        assert!(!out.contains("<img"), "out: {out}");
    }

    #[test]
    fn gfm_table_renders_header_and_rows() {
        let src = "| 機能 | 操作 | 出力先 |\n| --- | --- | --- |\n| 音声 | F1 | waveOut |\n| 録画 | F3 | GIF |";
        let out = render_markdown(src);
        assert!(out.contains("<table class=\"md-table\">"), "out: {out}");
        assert!(out.contains("<th>機能</th>"), "out: {out}");
        assert!(out.contains("<td>waveOut</td>"), "out: {out}");
        assert!(out.contains("<td>GIF</td>"), "out: {out}");
        assert!(!out.contains("| ---"), "out: {out}");
    }

    #[test]
    fn gfm_table_alignment_classes() {
        let src = "| a | b | c | d |\n| :--- | :---: | ---: | --- |\n| 1 | 2 | 3 | 4 |";
        let out = render_markdown(src);
        assert!(out.contains("<th class=\"ta-left\">a</th>"), "out: {out}");
        assert!(out.contains("<th class=\"ta-center\">b</th>"), "out: {out}");
        assert!(out.contains("<th class=\"ta-right\">c</th>"), "out: {out}");
        assert!(out.contains("<th>d</th>"), "out: {out}");
        assert!(out.contains("<td class=\"ta-right\">3</td>"), "out: {out}");
    }

    #[test]
    fn gfm_table_inline_markup_escaped_pipe_and_code_pipe() {
        let src = "| 項目 | 例 |\n| --- | --- |\n| **太字** と `a|b` | x \\| y |";
        let out = render_markdown(src);
        assert!(out.contains("<strong>太字</strong>"), "out: {out}");
        assert!(out.contains("<code>a|b</code>"), "out: {out}");
        assert!(out.contains("<td>x | y</td>"), "out: {out}");
    }

    #[test]
    fn gfm_table_pads_and_truncates_rows() {
        let src = "| a | b |\n| --- | --- |\n| 1 |\n| 1 | 2 | 3 |";
        let out = render_markdown(src);
        assert!(out.contains("<tr><td>1</td><td></td></tr>"), "out: {out}");
        assert!(out.contains("<tr><td>1</td><td>2</td></tr>"), "out: {out}");
    }

    #[test]
    fn non_table_pipes_stay_paragraphs() {
        // No delimiter row: not a table.
        let out = render_markdown("a | b\nc | d");
        assert!(!out.contains("<table"), "out: {out}");
        assert!(out.contains("<p>a | b<br>c | d</p>"), "out: {out}");
        // Delimiter cell count must match the header.
        let out = render_markdown("| a | b |\n| --- |\n| 1 | 2 |");
        assert!(!out.contains("<table"), "out: {out}");
        // A delimiter row alone is just text.
        let out = render_markdown("| --- | --- |");
        assert!(!out.contains("<table"), "out: {out}");
    }

    #[test]
    fn gfm_table_without_outer_pipes_and_after_paragraph() {
        let src = "説明文\n\na | b\n--- | ---\n1 | 2";
        let out = render_markdown(src);
        assert!(out.contains("<p>説明文</p>"), "out: {out}");
        assert!(out.contains("<th>a</th>"), "out: {out}");
        assert!(out.contains("<td>2</td>"), "out: {out}");
    }

    #[test]
    fn lists_group_and_switch_kinds() {
        assert_eq!(
            render_markdown("- one\n- two"),
            "<ul><li>one</li><li>two</li></ul>"
        );
        assert_eq!(
            render_markdown("1. one\n2. two"),
            "<ol><li>one</li><li>two</li></ol>"
        );
        assert_eq!(
            render_markdown("- a\n1. b"),
            "<ul><li>a</li></ul><ol><li>b</li></ol>"
        );
    }

    #[test]
    fn fenced_code_is_escaped_verbatim() {
        assert_eq!(
            render_markdown("```\nlet x = 1 < 2;\n```"),
            "<pre><code>let x = 1 &lt; 2;\n</code></pre>"
        );
    }

    #[test]
    fn heading_list_skips_code_fences() {
        let src = "# A\n```\n# not a heading\n```\n## B\ntext";
        assert_eq!(
            heading_list(src),
            vec![(1, "A".to_string()), (2, "B".to_string())]
        );
    }

    #[test]
    fn wiki_links_resolve_existing_and_missing() {
        let out = render_markdown_linked("[[Home]]", &ctx());
        assert!(out.contains("<a href=\"/demo/wiki/Home\">Home</a>"), "out: {out}");
        let out = render_markdown_linked("[[Missing]]", &ctx());
        assert!(out.contains("class=\"missing\""), "out: {out}");
        assert!(out.contains("/demo/wiki/new?title=Missing"), "out: {out}");
    }

    #[test]
    fn issue_refs_link_only_at_boundaries_and_when_existing() {
        let out = render_markdown_linked("Refs #3 done", &ctx());
        assert!(out.contains("<a href=\"/demo/issues/3\">#3</a>"), "out: {out}");
        // Unknown number: left as plain text.
        let out = render_markdown_linked("Refs #9 done", &ctx());
        assert!(!out.contains("issues/9"), "out: {out}");
        // No word boundary before '#': not a reference.
        let out = render_markdown_linked("a#3", &ctx());
        assert!(!out.contains("issues/3"), "out: {out}");
    }

    #[test]
    fn attachment_embeds_images_and_links_files() {
        let out = render_markdown_linked("![[img.png]]", &ctx());
        assert!(
            out.contains("<img src=\"/demo/wiki/Home/attachments/7\" alt=\"img.png\">"),
            "out: {out}"
        );
        let out = render_markdown_linked("![[doc.pdf]]", &ctx());
        assert!(
            out.contains("<a href=\"/demo/wiki/Home/attachments/8\">doc.pdf</a>"),
            "out: {out}"
        );
        // Unknown attachment name stays literal.
        let out = render_markdown_linked("![[nope.png]]", &ctx());
        assert!(out.contains("![[nope.png]]"), "out: {out}");
    }

    #[test]
    fn page_rendering_adds_heading_anchors() {
        let out = render_markdown_page("# A\n## B", &ctx());
        assert!(out.contains("<h3 id=\"h-1\">A</h3>"), "out: {out}");
        assert!(out.contains("<h4 id=\"h-2\">B</h4>"), "out: {out}");
    }
}
