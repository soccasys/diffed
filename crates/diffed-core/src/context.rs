use crate::diff::TextDiff;
use crate::types::RelPath;

/// Maximum number of lines to scan upward from a fold boundary so context lookup
/// stays bounded in microseconds even on 100k+ line files (`NFR-3`, `NFR-5`).
const MAX_SCAN_LINES: usize = 2_000;

/// Maximum character length of the formatted fold context label before truncation.
const MAX_LABEL_CHARS: usize = 110;

/// Detected language family for fold-banner context extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LangFamily {
    Rust,
    Python,
    JsTs,
    Go,
    CCpp,
    JvmCSharpSwift,
    RubyElixir,
    Php,
    Shell,
    Zig,
    Lua,
    Css,
    Markdown,
    TomlIni,
    Generic,
}

impl LangFamily {
    fn from_path(path: Option<&RelPath>) -> Self {
        let Some(ext) = path.and_then(RelPath::extension) else {
            return Self::Generic;
        };
        match ext.to_ascii_lowercase().as_str() {
            "rs" => Self::Rust,
            "py" | "pyi" => Self::Python,
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Self::JsTs,
            "go" => Self::Go,
            "c" | "h" | "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" | "m" | "mm" => Self::CCpp,
            "java" | "kt" | "kts" | "cs" | "swift" | "dart" | "scala" => Self::JvmCSharpSwift,
            "rb" | "rake" | "ex" | "exs" => Self::RubyElixir,
            "php" => Self::Php,
            "sh" | "bash" | "zsh" | "ksh" => Self::Shell,
            "zig" => Self::Zig,
            "lua" => Self::Lua,
            "css" | "scss" | "less" => Self::Css,
            "md" | "markdown" | "mdx" => Self::Markdown,
            "toml" | "ini" | "cfg" | "conf" => Self::TomlIni,
            _ => Self::Generic,
        }
    }

    fn is_brace_language(self) -> bool {
        matches!(
            self,
            Self::Rust
                | Self::JsTs
                | Self::Go
                | Self::CCpp
                | Self::JvmCSharpSwift
                | Self::Php
                | Self::Shell
                | Self::Zig
                | Self::Css
        )
    }

    fn is_end_keyword_language(self) -> bool {
        matches!(self, Self::RubyElixir | Self::Lua)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderKind {
    Container,
    Function,
}

/// Resolves a concise enclosing scope / function context header for the code immediately
/// following a collapsed fold banner (`collapsed_start..collapsed_start + hidden_lines`).
///
/// Mirrors `git diff`'s hunk function context (`@@ ... @@ fn foo(...)`), enhanced with
/// enclosing container context (e.g. `impl WorkspaceView › fn step_file(...)`) when nested.
/// Returns `None` for trailing end-of-file folds or when no enclosing scope applies.
pub fn fold_context_header(
    diff: &TextDiff,
    path: Option<&RelPath>,
    collapsed_start: usize,
    hidden_lines: usize,
) -> Option<String> {
    let collapsed_end = collapsed_start.saturating_add(hidden_lines);
    if collapsed_end == 0 || collapsed_end >= diff.rows.len() {
        // Nothing follows a trailing fold strip at the bottom of the file.
        return None;
    }

    let lang = LangFamily::from_path(path);
    match lang {
        LangFamily::Markdown => markdown_context_header(diff, collapsed_end),
        LangFamily::TomlIni => toml_ini_context_header(diff, collapsed_end),
        _ => code_context_header(diff, lang, collapsed_end),
    }
}

/// Returns the best line text at `row_idx`, preferring the new (right) side so renamed
/// functions reflect the updated name, falling back to left for deletion-only hunks.
fn row_text(diff: &TextDiff, row_idx: usize) -> Option<&str> {
    let row = diff.rows.get(row_idx)?;
    row.right
        .as_ref()
        .or(row.left.as_ref())
        .map(|s| s.text.as_str())
}

fn leading_indent(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols += 4,
            _ => break,
        }
    }
    cols
}

fn is_comment_or_blank(trimmed: &str, lang: LangFamily) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return true;
    }
    if matches!(
        lang,
        LangFamily::Python
            | LangFamily::RubyElixir
            | LangFamily::Shell
            | LangFamily::TomlIni
            | LangFamily::Generic
    ) && trimmed.starts_with('#')
    {
        return true;
    }
    if lang == LangFamily::Lua && trimmed.starts_with("--") {
        return true;
    }
    // Attributes / decorators / annotations sit just above a header; don't let them confuse anchor indent.
    if (lang == LangFamily::Rust && trimmed.starts_with("#["))
        || (matches!(lang, LangFamily::Python | LangFamily::JvmCSharpSwift | LangFamily::JsTs)
            && trimmed.starts_with('@'))
    {
        return true;
    }
    false
}

/// Finds the indentation anchor of the first meaningful visible line at or after `collapsed_end`.
fn anchor_indent_after(diff: &TextDiff, lang: LangFamily, collapsed_end: usize) -> Option<usize> {
    let scan_end = (collapsed_end + 12).min(diff.rows.len());
    for row_idx in collapsed_end..scan_end {
        let Some(raw) = row_text(diff, row_idx) else {
            continue;
        };
        let trimmed = raw.trim();
        if is_comment_or_blank(trimmed, lang) {
            continue;
        }
        let indent = leading_indent(raw);
        // If the first visible line is itself a block terminator (e.g. `}` or `end`),
        // allow matching the header at that exact indentation level.
        if (lang.is_brace_language() && trimmed.starts_with('}'))
            || (lang.is_end_keyword_language()
                && (trimmed == "end" || trimmed.starts_with("end ")))
        {
            return Some(indent + 1);
        }
        return Some(indent);
    }
    None
}

fn code_context_header(diff: &TextDiff, lang: LangFamily, collapsed_end: usize) -> Option<String> {
    let mut min_indent = anchor_indent_after(diff, lang, collapsed_end)?;
    if min_indent == 0 {
        // Top-level code (indent 0) right after the fold strip has no enclosing function/container.
        return None;
    }

    let scan_floor = collapsed_end.saturating_sub(MAX_SCAN_LINES);
    let mut inner_fn: Option<String> = None;
    let mut container: Option<String> = None;

    for row_idx in (scan_floor..collapsed_end).rev() {
        let Some(raw) = row_text(diff, row_idx) else {
            continue;
        };
        let trimmed = raw.trim();
        if is_comment_or_blank(trimmed, lang) {
            continue;
        }

        let indent = leading_indent(raw);

        // A closing brace / `end` at `indent` closes any scope started at `>= indent` above it.
        if (lang.is_brace_language() && trimmed.starts_with('}'))
            || (lang.is_end_keyword_language()
                && (trimmed == "end" || trimmed.starts_with("end ")))
        {
            min_indent = min_indent.min(indent);
            if min_indent == 0 {
                break;
            }
            continue;
        }

        if indent < min_indent {
            if let Some(kind) = classify_header(trimmed, lang) {
                let formatted = format_header_line(trimmed, lang);
                match kind {
                    HeaderKind::Function if inner_fn.is_none() => {
                        inner_fn = Some(formatted);
                        min_indent = indent;
                        if indent == 0 {
                            break;
                        }
                    }
                    HeaderKind::Container => {
                        container = Some(formatted);
                        break;
                    }
                    HeaderKind::Function => {
                        // Already captured innermost function; keep looking only for an enclosing container.
                        min_indent = indent;
                        if indent == 0 {
                            break;
                        }
                    }
                }
            } else if lang == LangFamily::Python && !starts_with_closing_punct(trimmed) {
                // In indentation-delimited Python, any non-continuation statement at a shallower
                // indent closes deeper blocks above it.
                min_indent = indent;
                if min_indent == 0 {
                    break;
                }
            }
        }
    }

    let label = match (container, inner_fn) {
        (Some(c), Some(f)) => format!("{c} › {f}"),
        (None, Some(f)) => f,
        (Some(c), None) => c,
        (None, None) => return None,
    };

    Some(truncate_label(&label, MAX_LABEL_CHARS))
}

fn starts_with_closing_punct(trimmed: &str) -> bool {
    trimmed.starts_with(')')
        || trimmed.starts_with(']')
        || trimmed.starts_with('}')
        || trimmed.starts_with(',')
}

fn markdown_context_header(diff: &TextDiff, collapsed_end: usize) -> Option<String> {
    let scan_floor = collapsed_end.saturating_sub(MAX_SCAN_LINES);
    let mut inner: Option<(usize, String)> = None;
    let mut parent: Option<(usize, String)> = None;

    for row_idx in (scan_floor..collapsed_end).rev() {
        let Some(raw) = row_text(diff, row_idx) else {
            continue;
        };
        let trimmed = raw.trim();
        let Some((level, heading)) = parse_markdown_heading(trimmed) else {
            continue;
        };
        match &inner {
            None => {
                inner = Some((level, heading));
                if level == 1 {
                    break;
                }
            }
            Some((inner_level, _)) if level < *inner_level => {
                parent = Some((level, heading));
                break;
            }
            _ => {}
        }
    }

    let label = match (parent, inner) {
        (Some((_, p)), Some((_, i))) => format!("{p} › {i}"),
        (None, Some((_, i))) => i,
        _ => return None,
    };
    Some(truncate_label(&label, MAX_LABEL_CHARS))
}

fn parse_markdown_heading(trimmed: &str) -> Option<(usize, String)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = trimmed[hashes..].strip_prefix(' ')?.trim();
    if rest.is_empty() {
        return None;
    }
    let cleaned = rest.trim_end_matches('#').trim();
    if cleaned.is_empty() {
        return None;
    }
    Some((hashes, format!("{} {cleaned}", &trimmed[..hashes])))
}

fn toml_ini_context_header(diff: &TextDiff, collapsed_end: usize) -> Option<String> {
    let scan_floor = collapsed_end.saturating_sub(MAX_SCAN_LINES);
    for row_idx in (scan_floor..collapsed_end).rev() {
        let Some(raw) = row_text(diff, row_idx) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
            return Some(truncate_label(trimmed, MAX_LABEL_CHARS));
        }
    }
    None
}

fn classify_header(trimmed: &str, lang: LangFamily) -> Option<HeaderKind> {
    match lang {
        LangFamily::Rust => classify_rust(trimmed),
        LangFamily::Python => classify_python(trimmed),
        LangFamily::JsTs => classify_jsts(trimmed),
        LangFamily::Go => classify_go(trimmed),
        LangFamily::CCpp => classify_ccpp(trimmed),
        LangFamily::JvmCSharpSwift => classify_jvm_csharp_swift(trimmed),
        LangFamily::RubyElixir => classify_ruby_elixir(trimmed),
        LangFamily::Php => classify_php(trimmed),
        LangFamily::Shell => classify_shell(trimmed),
        LangFamily::Zig => classify_zig(trimmed),
        LangFamily::Lua => classify_lua(trimmed),
        LangFamily::Css => classify_css(trimmed),
        LangFamily::Generic => classify_generic(trimmed),
        LangFamily::Markdown | LangFamily::TomlIni => None,
    }
}

fn strip_rust_qualifiers(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("pub") {
            let after_pub = if let Some(paren_rest) = rest.strip_prefix('(') {
                if let Some(close) = paren_rest.find(')') {
                    &paren_rest[close + 1..]
                } else {
                    break;
                }
            } else if rest.starts_with(char::is_whitespace) {
                rest
            } else {
                break;
            };
            s = after_pub;
            continue;
        }
        let mut advanced = false;
        for kw in ["default", "const", "async", "unsafe"] {
            if let Some(rest) = strip_keyword(s, kw) {
                s = rest;
                advanced = true;
                break;
            }
        }
        if !advanced
            && let Some(rest) = strip_keyword(s, "extern")
        {
            let rest = rest.trim_start();
            if let Some(quoted) = rest.strip_prefix('"')
                && let Some(end_q) = quoted.find('"')
            {
                s = &quoted[end_q + 1..];
            } else {
                s = rest;
            }
            advanced = true;
        }
        if !advanced {
            break;
        }
    }
    s.trim_start()
}

fn classify_rust(trimmed: &str) -> Option<HeaderKind> {
    let core = strip_rust_qualifiers(trimmed);
    if strip_keyword(core, "fn").is_some() {
        return Some(HeaderKind::Function);
    }
    if core.starts_with("impl<")
        || strip_keyword(core, "impl").is_some()
        || strip_keyword(core, "trait").is_some()
        || strip_keyword(core, "struct").is_some()
        || strip_keyword(core, "enum").is_some()
        || strip_keyword(core, "mod").is_some()
    {
        // Ignore single-line `mod foo;` declarations (not enclosing blocks).
        if trimmed.ends_with(';') {
            return None;
        }
        return Some(HeaderKind::Container);
    }
    None
}

fn classify_python(trimmed: &str) -> Option<HeaderKind> {
    if strip_keyword(trimmed, "def").is_some()
        || strip_keyword(trimmed, "async")
            .and_then(|r| strip_keyword(r.trim_start(), "def"))
            .is_some()
    {
        return Some(HeaderKind::Function);
    }
    if strip_keyword(trimmed, "class").is_some() {
        return Some(HeaderKind::Container);
    }
    None
}

fn classify_jsts(trimmed: &str) -> Option<HeaderKind> {
    let mut s = trimmed;
    loop {
        let mut advanced = false;
        for kw in [
            "export",
            "default",
            "declare",
            "abstract",
            "async",
            "public",
            "private",
            "protected",
            "static",
            "readonly",
            "override",
            "get",
            "set",
        ] {
            if let Some(rest) = strip_keyword(s, kw) {
                s = rest.trim_start();
                advanced = true;
                break;
            }
        }
        if !advanced {
            break;
        }
    }

    if strip_keyword(s, "class").is_some()
        || strip_keyword(s, "interface").is_some()
        || strip_keyword(s, "namespace").is_some()
        || strip_keyword(s, "enum").is_some()
    {
        return Some(HeaderKind::Container);
    }
    if strip_keyword(s, "function").is_some() || s.starts_with("function*") {
        return Some(HeaderKind::Function);
    }
    // Arrow function binding: `const handleClick = (...) => {`
    if (strip_keyword(s, "const").is_some()
        || strip_keyword(s, "let").is_some()
        || strip_keyword(s, "var").is_some())
        && s.contains("=>")
        && s.contains('(')
    {
        return Some(HeaderKind::Function);
    }
    // Class / object method definition: `handleEvent(ev: MouseEvent) {`
    if looks_like_method_signature(s) {
        return Some(HeaderKind::Function);
    }
    None
}

fn classify_go(trimmed: &str) -> Option<HeaderKind> {
    if strip_keyword(trimmed, "func").is_some() {
        return Some(HeaderKind::Function);
    }
    if strip_keyword(trimmed, "type").is_some()
        && (trimmed.contains("struct") || trimmed.contains("interface"))
        && trimmed.ends_with('{')
    {
        return Some(HeaderKind::Container);
    }
    None
}

fn classify_ccpp(trimmed: &str) -> Option<HeaderKind> {
    if trimmed.ends_with(';') || trimmed.starts_with('#') {
        return None;
    }
    let s = strip_prefix_keywords(trimmed, &["template", "typedef", "static", "inline", "virtual", "constexpr", "extern"]);
    if strip_keyword(s, "class").is_some()
        || strip_keyword(s, "struct").is_some()
        || strip_keyword(s, "namespace").is_some()
        || strip_keyword(s, "enum").is_some()
        || trimmed.starts_with("@implementation ")
        || trimmed.starts_with("@interface ")
    {
        return Some(HeaderKind::Container);
    }
    // Function/method definition: contains `(` and is not a control-flow keyword or assignment.
    if let Some(paren_pos) = trimmed.find('(') {
        let before = trimmed[..paren_pos].trim();
        if !before.is_empty()
            && !before.contains('=')
            && !starts_with_control_flow(before)
            && !before.starts_with("return")
            && (trimmed.ends_with('{') || trimmed.ends_with(')') || trimmed.ends_with("const") || trimmed.ends_with("override"))
        {
            return Some(HeaderKind::Function);
        }
    }
    None
}

fn classify_jvm_csharp_swift(trimmed: &str) -> Option<HeaderKind> {
    if trimmed.ends_with(';') {
        return None;
    }
    let s = strip_prefix_keywords(
        trimmed,
        &[
            "public",
            "private",
            "protected",
            "internal",
            "fileprivate",
            "open",
            "static",
            "final",
            "abstract",
            "sealed",
            "data",
            "value",
            "inline",
            "suspend",
            "override",
            "virtual",
            "async",
            "partial",
            "mutating",
            "nonmutating",
            "synchronized",
        ],
    );
    for kw in [
        "class",
        "interface",
        "enum",
        "record",
        "struct",
        "object",
        "actor",
        "extension",
        "protocol",
        "namespace",
        "trait",
    ] {
        if strip_keyword(s, kw).is_some() {
            return Some(HeaderKind::Container);
        }
    }
    if strip_keyword(s, "fun").is_some()
        || strip_keyword(s, "func").is_some()
        || strip_keyword(s, "def").is_some()
        || strip_keyword(s, "init").is_some()
        || s.starts_with("init(")
    {
        return Some(HeaderKind::Function);
    }
    if looks_like_method_signature(s) {
        return Some(HeaderKind::Function);
    }
    None
}

fn classify_ruby_elixir(trimmed: &str) -> Option<HeaderKind> {
    if strip_keyword(trimmed, "def").is_some() || strip_keyword(trimmed, "defp").is_some() {
        return Some(HeaderKind::Function);
    }
    if strip_keyword(trimmed, "class").is_some()
        || strip_keyword(trimmed, "module").is_some()
        || strip_keyword(trimmed, "defmodule").is_some()
    {
        return Some(HeaderKind::Container);
    }
    None
}

fn classify_php(trimmed: &str) -> Option<HeaderKind> {
    let s = strip_prefix_keywords(
        trimmed,
        &["public", "private", "protected", "static", "final", "abstract", "readonly"],
    );
    if strip_keyword(s, "function").is_some() {
        return Some(HeaderKind::Function);
    }
    for kw in ["class", "interface", "trait", "enum", "namespace"] {
        if strip_keyword(s, kw).is_some() {
            return Some(HeaderKind::Container);
        }
    }
    None
}

fn classify_shell(trimmed: &str) -> Option<HeaderKind> {
    if strip_keyword(trimmed, "function").is_some() {
        return Some(HeaderKind::Function);
    }
    if let Some(idx) = trimmed.find("()") {
        let name = trimmed[..idx].trim();
        if !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && !starts_with_control_flow(name)
        {
            return Some(HeaderKind::Function);
        }
    }
    None
}

fn classify_zig(trimmed: &str) -> Option<HeaderKind> {
    let s = strip_prefix_keywords(trimmed, &["pub", "export", "extern", "inline", "comptime"]);
    if strip_keyword(s, "fn").is_some() {
        return Some(HeaderKind::Function);
    }
    if strip_keyword(s, "const").is_some()
        && (s.contains("= struct") || s.contains("= enum") || s.contains("= union"))
    {
        return Some(HeaderKind::Container);
    }
    None
}

fn classify_lua(trimmed: &str) -> Option<HeaderKind> {
    let s = strip_prefix_keywords(trimmed, &["local"]);
    if strip_keyword(s, "function").is_some() {
        return Some(HeaderKind::Function);
    }
    None
}

fn classify_css(trimmed: &str) -> Option<HeaderKind> {
    if trimmed.ends_with('{') && !trimmed.starts_with('}') {
        if trimmed.starts_with("@media")
            || trimmed.starts_with("@supports")
            || trimmed.starts_with("@layer")
            || trimmed.starts_with("@keyframes")
        {
            return Some(HeaderKind::Container);
        }
        return Some(HeaderKind::Function);
    }
    None
}

fn classify_generic(trimmed: &str) -> Option<HeaderKind> {
    let s = strip_prefix_keywords(
        trimmed,
        &["pub", "public", "private", "protected", "export", "static", "async", "local"],
    );
    for kw in ["fn", "def", "func", "function", "sub", "proc"] {
        if strip_keyword(s, kw).is_some() {
            return Some(HeaderKind::Function);
        }
    }
    for kw in ["class", "struct", "impl", "trait", "interface", "module", "namespace"] {
        if strip_keyword(s, kw).is_some() && !trimmed.ends_with(';') {
            return Some(HeaderKind::Container);
        }
    }
    None
}

fn looks_like_method_signature(s: &str) -> bool {
    if s.ends_with(';') {
        return false;
    }
    let Some(paren_pos) = s.find('(') else {
        return false;
    };
    let before = s[..paren_pos].trim();
    if before.is_empty()
        || before.contains('=')
        || before.contains('.')
        || starts_with_control_flow(before)
    {
        return false;
    }
    // Require a block opener `{` (or multi-line signature ending in `(` or `,`) so ordinary function calls don't match.
    s.ends_with('{') || s.ends_with('(') || s.ends_with(',')
}

fn starts_with_control_flow(s: &str) -> bool {
    let first = s
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    matches!(
        first,
        "if" | "else"
            | "for"
            | "while"
            | "switch"
            | "match"
            | "catch"
            | "try"
            | "return"
            | "throw"
            | "yield"
            | "await"
            | "new"
            | "delete"
            | "sizeof"
            | "typeof"
            | "case"
            | "do"
            | "with"
            | "assert"
    )
}

fn strip_keyword<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest)
    } else {
        None
    }
}

fn strip_prefix_keywords<'a>(mut s: &'a str, keywords: &[&str]) -> &'a str {
    loop {
        s = s.trim_start();
        let mut advanced = false;
        for &kw in keywords {
            if let Some(rest) = strip_keyword(s, kw) {
                s = rest;
                advanced = true;
                break;
            }
        }
        if !advanced {
            break;
        }
    }
    s.trim_start()
}

fn format_header_line(trimmed: &str, lang: LangFamily) -> String {
    // Strip trailing `{`, `:`, or `=> {` cleanly so the label reads concisely.
    let mut s = trimmed.trim();
    if let Some(stripped) = s.strip_suffix('{') {
        s = stripped.trim_end();
    }
    if lang == LangFamily::JsTs
        && let Some(stripped) = s.strip_suffix("=>")
    {
        s = stripped.trim_end();
    }
    if lang == LangFamily::Python
        && let Some(stripped) = s.strip_suffix(':')
    {
        s = stripped.trim_end();
    }
    if lang == LangFamily::Rust
        && let Some(idx) = s.find(" where ")
    {
        s = s[..idx].trim_end();
    }
    // Collapse internal runs of whitespace into single spaces.
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    // If a multi-line signature ended at `(` or `,`, append `…)` so it reads naturally.
    if out.ends_with('(') {
        out.push_str("…)");
    } else if out.ends_with(',') {
        out.pop();
        out.push_str(", …)");
    }
    out
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{FileDiffBody, compute_file_diff_with_path};
    use crate::fold::{DisplayRow, FoldProjection};
    use crate::types::{DiffOptions, DisplayRowIndex};

    fn diff_and_first_fold_context(path: &str, left: &str, right: &str) -> Vec<Option<String>> {
        let rel = RelPath::new(path);
        let FileDiffBody::Text(diff) = compute_file_diff_with_path(
            Some(&rel),
            Some(left.as_bytes()),
            Some(right.as_bytes()),
            &DiffOptions::default(),
        ) else {
            panic!("expected text diff");
        };
        let fold = FoldProjection::from_diff(&diff, 3, true);
        let mut results = Vec::new();
        for i in 0..fold.display_len() {
            if let Some(DisplayRow::FoldBanner {
                start_aligned,
                hidden_lines,
                ..
            }) = fold.display_to_row(DisplayRowIndex(i))
            {
                results.push(fold_context_header(
                    &diff,
                    Some(&rel),
                    start_aligned.0,
                    hidden_lines,
                ));
            }
        }
        results
    }

    #[test]
    fn rust_impl_and_multiline_fn_context_and_trailing_fold_is_none() {
        let mut left = vec![
            "pub struct WorkspaceView {".to_string(),
            "    x: usize,".to_string(),
            "}".to_string(),
            "impl WorkspaceView {".to_string(),
            "    pub fn step_file(".to_string(),
            "        &mut self,".to_string(),
            "        delta: isize,".to_string(),
            "    ) {".to_string(),
        ];
        for i in 0..25 {
            left.push(format!("        let line_{i} = {i};"));
        }
        left.push("        let target = 1;".to_string());
        for i in 0..15 {
            left.push(format!("        let after_{i} = {i};"));
        }
        left.push("    }".to_string());
        left.push("}".to_string());

        let mut right = left.clone();
        let idx = right.iter().position(|l| l.contains("let target = 1;")).unwrap();
        right[idx] = "        let target = 2;".to_string();

        let contexts = diff_and_first_fold_context(
            "crates/diffed/src/workspace.rs",
            &left.join("\n"),
            &right.join("\n"),
        );
        // Leading fold before the hunk -> shows `impl WorkspaceView › pub fn step_file(…)`;
        // trailing fold at end of file -> `None`.
        assert_eq!(contexts.len(), 2);
        assert_eq!(
            contexts[0].as_deref(),
            Some("impl WorkspaceView › pub fn step_file(…)")
        );
        assert_eq!(contexts[1], None);
    }

    #[test]
    fn closed_previous_function_does_not_leak_into_top_level_or_sibling_fn() {
        let mut left = vec![
            "fn finished_fn() {".to_string(),
            "    let a = 1;".to_string(),
            "}".to_string(),
        ];
        for i in 0..20 {
            left.push(format!("// filler comment {i}"));
        }
        left.push("const TOP_LEVEL: usize = 1;".to_string());

        let mut right = left.clone();
        *right.last_mut().unwrap() = "const TOP_LEVEL: usize = 2;".to_string();

        let contexts = diff_and_first_fold_context("src/lib.rs", &left.join("\n"), &right.join("\n"));
        assert_eq!(contexts, vec![None]);
    }

    #[test]
    fn python_class_and_def_context() {
        let mut left = vec![
            "class ReviewService:".to_string(),
            "    def apply_patch(self, path: str):".to_string(),
        ];
        for i in 0..20 {
            left.push(format!("        step_{i} = {i}"));
        }
        left.push("        return False".to_string());

        let mut right = left.clone();
        *right.last_mut().unwrap() = "        return True".to_string();

        let contexts =
            diff_and_first_fold_context("service/review.py", &left.join("\n"), &right.join("\n"));
        assert_eq!(
            contexts,
            vec![Some(
                "class ReviewService › def apply_patch(self, path: str)".to_string()
            )]
        );
    }

    #[test]
    fn typescript_class_method_ignores_control_flow_blocks() {
        let mut left = vec![
            "export class DiffController {".to_string(),
            "  async loadFile(id: string) {".to_string(),
            "    if (id.length > 0) {".to_string(),
        ];
        for i in 0..20 {
            left.push(format!("      const v{i} = {i};"));
        }
        left.push("      return oldValue;".to_string());
        left.push("    }".to_string());
        left.push("  }".to_string());
        left.push("}".to_string());

        let mut right = left.clone();
        let idx = right.iter().position(|l| l.contains("oldValue")).unwrap();
        right[idx] = "      return newValue;".to_string();

        let contexts = diff_and_first_fold_context(
            "src/controller.ts",
            &left.join("\n"),
            &right.join("\n"),
        );
        assert_eq!(
            contexts[0].as_deref(),
            Some("export class DiffController › async loadFile(id: string)")
        );
    }

    #[test]
    fn markdown_nested_headings_and_toml_section_context() {
        let mut md_left = vec![
            "# Architecture".to_string(),
            "".to_string(),
            "## 4. Pipeline".to_string(),
        ];
        for i in 0..20 {
            md_left.push(format!("Paragraph line {i}."));
        }
        md_left.push("Old detail.".to_string());
        let mut md_right = md_left.clone();
        *md_right.last_mut().unwrap() = "New detail.".to_string();

        let md_ctx =
            diff_and_first_fold_context("ARCHITECTURE.md", &md_left.join("\n"), &md_right.join("\n"));
        assert_eq!(
            md_ctx,
            vec![Some("# Architecture › ## 4. Pipeline".to_string())]
        );

        let mut toml_left = vec!["[workspace.dependencies]".to_string()];
        for i in 0..20 {
            toml_left.push(format!("dep_{i} = \"1.0\""));
        }
        toml_left.push("gpui = \"0.2\"".to_string());
        let mut toml_right = toml_left.clone();
        *toml_right.last_mut().unwrap() = "gpui = \"0.3\"".to_string();

        let toml_ctx =
            diff_and_first_fold_context("Cargo.toml", &toml_left.join("\n"), &toml_right.join("\n"));
        assert_eq!(toml_ctx, vec![Some("[workspace.dependencies]".to_string())]);
    }
}
