//! Fast, theme-aware, linear-time syntax highlighter for Markdown fenced code blocks.
//!
//! Avoids backtracking TextMate regex grammars on the UI thread while preserving
//! active [`HighlightTheme`] token colors (Dark, Light, High-Contrast, and imported
//! Zed themes) across common programming, query, shell, config, and markup languages.

use std::cell::RefCell;
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::base::text::CodeBlock;
use gpui_kit::component::highlighter::HighlightTheme;
use gpui_kit::{HighlightStyle, SharedString};

/// Shared callback signature accepted by `gpui_kit::base::TextView::shared_code_block_highlighter`.
pub(crate) type CodeBlockHighlighter =
    dyn Fn(&CodeBlock) -> Vec<(Range<usize>, HighlightStyle)> + Send + Sync;

/// Pre-resolved syntax styles extracted once per [`HighlightTheme`] pointer.
#[derive(Clone, Copy, Default)]
struct SyntaxPalette {
    comment: Option<HighlightStyle>,
    doc_comment: Option<HighlightStyle>,
    string: Option<HighlightStyle>,
    keyword: Option<HighlightStyle>,
    function: Option<HighlightStyle>,
    type_name: Option<HighlightStyle>,
    number: Option<HighlightStyle>,
    boolean: Option<HighlightStyle>,
    constant: Option<HighlightStyle>,
    operator: Option<HighlightStyle>,
    attribute: Option<HighlightStyle>,
    tag: Option<HighlightStyle>,
    property: Option<HighlightStyle>,
    special_var: Option<HighlightStyle>,
    diff_add: Option<HighlightStyle>,
    diff_del: Option<HighlightStyle>,
    diff_hunk: Option<HighlightStyle>,
}

impl SyntaxPalette {
    fn from_theme(theme: &HighlightTheme) -> Self {
        let s = &theme.style.syntax;
        let pick = |name: &str| s.style(name);
        let comment = pick("comment");
        let string = pick("string");
        let keyword = pick("keyword");
        let number = pick("number");
        let constant = pick("constant").or(number);
        let type_name = pick("type").or_else(|| pick("constructor"));
        let function = pick("function");
        Self {
            comment,
            doc_comment: pick("comment.doc").or(comment),
            string,
            keyword,
            function,
            type_name,
            number,
            boolean: pick("boolean").or(constant),
            constant,
            operator: pick("operator"),
            attribute: pick("attribute").or(constant),
            tag: pick("tag").or(keyword),
            property: pick("property").or(function),
            special_var: pick("variable.special").or(keyword),
            diff_add: string,
            diff_del: pick("operator").or(constant).or(keyword),
            diff_hunk: pick("title").or(function).or(keyword),
        }
    }
}

/// Returns a cached [`CodeBlockHighlighter`] bound to `highlight_theme`.
///
/// Caching by `Arc::ptr_eq` ensures `gpui-kit`'s `CodeBlock` internal highlight cache
/// hits across frames whenever the active theme has not changed.
pub(crate) fn shared_code_block_highlighter(
    highlight_theme: &Arc<HighlightTheme>,
) -> Arc<CodeBlockHighlighter> {
    const CAPACITY: usize = 4;
    type Cache = Vec<(Arc<HighlightTheme>, Arc<CodeBlockHighlighter>)>;
    thread_local! {
        static SHARED: RefCell<Cache> = const { RefCell::new(Vec::new()) };
    }

    SHARED.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((_, hl)) = cache
            .iter()
            .find(|(theme, _)| Arc::ptr_eq(theme, highlight_theme))
        {
            return Arc::clone(hl);
        }
        let palette = SyntaxPalette::from_theme(highlight_theme);
        let hl: Arc<CodeBlockHighlighter> = Arc::new(move |block: &CodeBlock| {
            let Some(lang) = block.lang() else {
                return Vec::new();
            };
            let code: SharedString = block.code();
            highlight_code_block(lang.as_ref(), code.as_ref(), &palette)
        });
        if cache.len() >= CAPACITY {
            cache.remove(0);
        }
        cache.push((Arc::clone(highlight_theme), Arc::clone(&hl)));
        hl
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Plain,
    Rust,
    JsTs,
    Python,
    Sql,
    Json,
    Go,
    CFamily,
    Shell,
    YamlToml,
    Markup,
    Css,
    ScriptHash,
    Diff,
    Generic,
}

impl Lang {
    fn from_info(raw: &str) -> Self {
        // Handle fenced code info strings like `rust:src/lib.rs` or `ts title="foo"`.
        let token = raw
            .trim()
            .split(|c: char| c.is_whitespace() || c == ':' || c == ',')
            .next()
            .unwrap_or("")
            .trim_start_matches('.');
        if token.is_empty() {
            return Self::Plain;
        }
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "text" | "txt" | "plaintext" | "plain" | "none" | "output" => Self::Plain,
            "rs" | "rust" => Self::Rust,
            "js" | "jsx" | "javascript" | "mjs" | "cjs" | "ts" | "tsx" | "typescript" | "mts"
            | "cts" => Self::JsTs,
            "py" | "python" | "pyi" | "python3" => Self::Python,
            "sql" | "postgres" | "postgresql" | "pgsql" | "mysql" | "sqlite" | "tsql" | "plsql" => {
                Self::Sql
            }
            "json" | "jsonc" | "json5" | "jsonl" => Self::Json,
            "go" | "golang" => Self::Go,
            "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "c++" | "objc" | "java" | "kt"
            | "kts" | "kotlin" | "swift" | "cs" | "csharp" | "c#" | "zig" | "dart" | "scala"
            | "groovy" | "proto" | "protobuf" | "glsl" | "wgsl" | "hlsl" | "solidity" | "sol" => {
                Self::CFamily
            }
            "sh" | "bash" | "zsh" | "fish" | "shell" | "console" | "dockerfile" | "docker"
            | "makefile" | "make" | "mk" | "cmake" | "powershell" | "ps1" | "pwsh" => Self::Shell,
            "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf" | "env" | "dotenv" | "properties" => {
                Self::YamlToml
            }
            "html" | "htm" | "xml" | "svg" | "xhtml" | "vue" | "svelte" | "astro" => Self::Markup,
            "css" | "scss" | "sass" | "less" => Self::Css,
            "rb" | "ruby" | "php" | "lua" | "perl" | "pl" | "r" | "elixir" | "ex" | "exs"
            | "nim" | "nix" | "hcl" | "tf" | "terraform" => Self::ScriptHash,
            "diff" | "patch" | "udiff" => Self::Diff,
            _ => Self::Generic,
        }
    }

    const fn has_slash_comments(self) -> bool {
        matches!(
            self,
            Self::Rust
                | Self::JsTs
                | Self::Go
                | Self::CFamily
                | Self::Json
                | Self::Css
                | Self::Generic
        )
    }

    const fn has_block_comments(self) -> bool {
        matches!(
            self,
            Self::Rust
                | Self::JsTs
                | Self::Go
                | Self::CFamily
                | Self::Sql
                | Self::Css
                | Self::Generic
        )
    }

    const fn has_hash_comments(self) -> bool {
        matches!(
            self,
            Self::Python | Self::Shell | Self::YamlToml | Self::ScriptHash | Self::Generic
        )
    }

    const fn has_dash_comments(self) -> bool {
        matches!(self, Self::Sql | Self::ScriptHash)
    }
}

#[inline]
fn push_span(
    out: &mut Vec<(Range<usize>, HighlightStyle)>,
    range: Range<usize>,
    style: Option<HighlightStyle>,
) {
    if range.start < range.end
        && let Some(style) = style
    {
        out.push((range, style));
    }
}

fn highlight_code_block(
    lang_str: &str,
    code: &str,
    p: &SyntaxPalette,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let lang = Lang::from_info(lang_str);
    if lang == Lang::Plain || code.is_empty() {
        return Vec::new();
    }
    match lang {
        Lang::Diff => highlight_diff(code, p),
        Lang::Markup => highlight_markup(code, p),
        Lang::Json => highlight_json(code, p),
        Lang::YamlToml => highlight_yaml_toml(code, p),
        Lang::Css => highlight_css(code, p),
        _ => highlight_program(lang, code, p),
    }
}

fn highlight_diff(code: &str, p: &SyntaxPalette) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut out = Vec::new();
    let mut offset = 0;
    for line in code.split_inclusive('\n') {
        let end = offset + line.trim_end_matches(['\r', '\n']).len();
        if line.starts_with("@@") {
            push_span(&mut out, offset..end, p.diff_hunk);
        } else if line.starts_with('+') && !line.starts_with("+++") {
            push_span(&mut out, offset..end, p.diff_add);
        } else if line.starts_with('-') && !line.starts_with("---") {
            push_span(&mut out, offset..end, p.diff_del);
        } else if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") {
            push_span(&mut out, offset..end, p.comment);
        }
        offset += line.len();
    }
    out
}

fn highlight_json(code: &str, p: &SyntaxPalette) -> Vec<(Range<usize>, HighlightStyle)> {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len / 16);
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            let start = i;
            i = scan_to_eol(bytes, i + 2);
            push_span(&mut out, start..i, p.comment);
            continue;
        }
        if b == b'"' {
            let start = i;
            i = scan_quoted(bytes, i, b'"', true);
            let mut look = i;
            while look < len && matches!(bytes[look], b' ' | b'\t') {
                look += 1;
            }
            let style = if look < len && bytes[look] == b':' {
                p.property.or(p.keyword)
            } else {
                p.string
            };
            push_span(&mut out, start..i, style);
            continue;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1].is_ascii_digit() || b.is_ascii_digit() {
            let start = i;
            i = scan_number(bytes, i);
            push_span(&mut out, start..i, p.number);
            continue;
        }
        if b.is_ascii_alphabetic() {
            let start = i;
            while i < len && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            match &code[start..i] {
                "true" | "false" => push_span(&mut out, start..i, p.boolean),
                "null" => push_span(&mut out, start..i, p.constant),
                _ => {}
            }
            continue;
        }
        i += utf8_step(code, i);
    }
    out
}

fn highlight_yaml_toml(code: &str, p: &SyntaxPalette) -> Vec<(Range<usize>, HighlightStyle)> {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len / 16);
    let mut i = 0;
    let mut at_line_start = true;
    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            at_line_start = true;
            i += 1;
            continue;
        }
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            continue;
        }
        if b == b'#' {
            let start = i;
            i = scan_to_eol(bytes, i + 1);
            push_span(&mut out, start..i, p.comment);
            continue;
        }
        if at_line_start && b == b'[' {
            let start = i;
            let eol = scan_to_eol(bytes, i + 1);
            if let Some(rel) = bytes[i..eol].iter().position(|&c| c == b']') {
                let end = (i + rel + 1).min(eol);
                let end = if end < eol && bytes[end] == b']' {
                    end + 1
                } else {
                    end
                };
                push_span(&mut out, start..end, p.type_name.or(p.keyword));
                i = end;
                at_line_start = false;
                continue;
            }
        }
        if b == b'"' || b == b'\'' {
            let start = i;
            i = scan_quoted(bytes, i, b, b == b'"');
            push_span(&mut out, start..i, p.string);
            at_line_start = false;
            continue;
        }
        if at_line_start && (b.is_ascii_alphabetic() || b == b'_' || b == b'-') {
            let start = i;
            if b == b'-' && i + 1 < len && bytes[i + 1] == b' ' {
                i += 2;
                continue;
            }
            let mut j = i;
            while j < len
                && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'-' | b'.'))
            {
                j += 1;
            }
            let mut look = j;
            while look < len && bytes[look] == b' ' {
                look += 1;
            }
            if look < len && (bytes[look] == b':' || bytes[look] == b'=') {
                push_span(&mut out, start..j, p.property.or(p.keyword));
                i = look + 1;
                at_line_start = false;
                continue;
            }
        }
        at_line_start = false;
        if b.is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
        {
            let start = i;
            i = scan_number(bytes, i);
            push_span(&mut out, start..i, p.number);
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            match &code[start..i] {
                "true" | "false" | "yes" | "no" => push_span(&mut out, start..i, p.boolean),
                "null" | "nil" => push_span(&mut out, start..i, p.constant),
                _ => {}
            }
            continue;
        }
        i += utf8_step(code, i);
    }
    out
}

fn highlight_markup(code: &str, p: &SyntaxPalette) -> Vec<(Range<usize>, HighlightStyle)> {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len / 16);
    let mut i = 0;
    while i < len {
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                let start = i;
                i += 4;
                while i + 2 < len {
                    if bytes[i] == b'-' && bytes[i + 1] == b'-' && bytes[i + 2] == b'>' {
                        i += 3;
                        break;
                    }
                    i += 1;
                }
                if i + 2 >= len && !bytes[start..i].ends_with(b"-->") {
                    i = len;
                }
                push_span(&mut out, start..i, p.comment);
                continue;
            }
            i += 1;
            if i < len && matches!(bytes[i], b'/' | b'!' | b'?') {
                i += 1;
            }
            let tag_start = i;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':'))
            {
                i += 1;
            }
            push_span(&mut out, tag_start..i, p.tag);
            // Attributes inside tag until `>`
            while i < len && bytes[i] != b'>' {
                let b = bytes[i];
                if b == b'"' || b == b'\'' {
                    let s = i;
                    i = scan_quoted(bytes, i, b, false);
                    push_span(&mut out, s..i, p.string);
                } else if b.is_ascii_alphabetic() || matches!(b, b'_' | b'@' | b':') {
                    let s = i;
                    while i < len
                        && (bytes[i].is_ascii_alphanumeric()
                            || matches!(bytes[i], b'-' | b'_' | b':' | b'.' | b'@'))
                    {
                        i += 1;
                    }
                    push_span(&mut out, s..i, p.attribute);
                } else {
                    i += utf8_step(code, i);
                }
            }
            if i < len && bytes[i] == b'>' {
                i += 1;
            }
            continue;
        }
        i += utf8_step(code, i);
    }
    out
}

fn highlight_css(code: &str, p: &SyntaxPalette) -> Vec<(Range<usize>, HighlightStyle)> {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len / 16);
    let mut i = 0;
    let mut in_block = false;
    while i < len {
        let b = bytes[i];
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
            i = scan_block_comment(bytes, i + 2, false);
            push_span(&mut out, start..i, p.comment);
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            let start = i;
            i = scan_to_eol(bytes, i + 2);
            push_span(&mut out, start..i, p.comment);
            continue;
        }
        if b == b'{' {
            in_block = true;
            i += 1;
            continue;
        }
        if b == b'}' {
            in_block = false;
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let start = i;
            i = scan_quoted(bytes, i, b, true);
            push_span(&mut out, start..i, p.string);
            continue;
        }
        if b == b'@' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
            push_span(&mut out, start..i, p.keyword);
            continue;
        }
        if b == b'#' && i + 1 < len && bytes[i + 1].is_ascii_hexdigit() {
            let start = i;
            i += 1;
            while i < len && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            push_span(&mut out, start..i, p.constant);
            continue;
        }
        if b.is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'-')
        {
            let start = i;
            i = scan_number(bytes, i);
            while i < len && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'%') {
                i += 1;
            }
            push_span(&mut out, start..i, p.number);
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'-' || b == b'.' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_')) {
                i += 1;
            }
            let mut look = i;
            while look < len && bytes[look] == b' ' {
                look += 1;
            }
            if in_block && look < len && bytes[look] == b':' {
                push_span(&mut out, start..i, p.property);
            } else if !in_block {
                push_span(&mut out, start..i, p.tag);
            } else if look < len && bytes[look] == b'(' {
                push_span(&mut out, start..i, p.function);
            }
            continue;
        }
        i += utf8_step(code, i);
    }
    out
}

fn highlight_program(
    lang: Lang,
    code: &str,
    p: &SyntaxPalette,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len / 12);
    let mut i = 0;

    while i < len {
        let b = bytes[i];

        // Fast-skip ASCII whitespace.
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comments: `//`, `///`, `//!`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' && lang.has_slash_comments() {
            let start = i;
            let is_doc = i + 2 < len && matches!(bytes[i + 2], b'/' | b'!');
            i = scan_to_eol(bytes, i + 2);
            push_span(
                &mut out,
                start..i,
                if is_doc { p.doc_comment } else { p.comment },
            );
            continue;
        }

        // Block comments: `/* ... */` (nested in Rust)
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' && lang.has_block_comments() {
            let start = i;
            let is_doc =
                i + 2 < len && bytes[i + 2] == b'*' && !(i + 3 < len && bytes[i + 3] == b'/');
            i = scan_block_comment(bytes, i + 2, lang == Lang::Rust);
            push_span(
                &mut out,
                start..i,
                if is_doc { p.doc_comment } else { p.comment },
            );
            continue;
        }

        // Hash comments (`# ...`) and Rust attributes (`#[...]` / `#![...]`)
        if b == b'#' {
            if lang == Lang::Rust
                && i + 1 < len
                && (bytes[i + 1] == b'['
                    || (bytes[i + 1] == b'!' && i + 2 < len && bytes[i + 2] == b'['))
            {
                let start = i;
                i += if bytes[i + 1] == b'!' { 3 } else { 2 };
                let mut depth = 1usize;
                while i < len && depth > 0 {
                    match bytes[i] {
                        b'[' => depth += 1,
                        b']' => depth -= 1,
                        b'"' => {
                            i = scan_quoted(bytes, i, b'"', true);
                            continue;
                        }
                        _ => {}
                    }
                    i += 1;
                }
                push_span(&mut out, start..i, p.attribute);
                continue;
            }
            if lang == Lang::CFamily {
                let start = i;
                i += 1;
                while i < len && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                push_span(&mut out, start..i, p.keyword);
                continue;
            }
            if lang.has_hash_comments() {
                let start = i;
                i = scan_to_eol(bytes, i + 1);
                push_span(&mut out, start..i, p.comment);
                continue;
            }
        }

        // SQL / Lua `--` line comments
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' && lang.has_dash_comments() {
            let start = i;
            i = scan_to_eol(bytes, i + 2);
            push_span(&mut out, start..i, p.comment);
            continue;
        }

        // Python / JS / Java / TS decorators (`@decorator`)
        if b == b'@'
            && matches!(
                lang,
                Lang::Python | Lang::JsTs | Lang::CFamily | Lang::Generic
            )
        {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.')) {
                i += 1;
            }
            if i > start + 1 {
                push_span(&mut out, start..i, p.attribute);
                continue;
            }
        }

        // Shell `$VAR` / `${VAR}`
        if b == b'$' && lang == Lang::Shell {
            let start = i;
            i += 1;
            if i < len && bytes[i] == b'{' {
                i += 1;
                while i < len && bytes[i] != b'}' && bytes[i] != b'\n' {
                    i += 1;
                }
                if i < len && bytes[i] == b'}' {
                    i += 1;
                }
            } else {
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
            }
            push_span(&mut out, start..i, p.special_var);
            continue;
        }

        // Python triple-quoted strings (`"""..."""` / `'''...'''`)
        if lang == Lang::Python
            && (b == b'"' || b == b'\'')
            && i + 2 < len
            && bytes[i + 1] == b
            && bytes[i + 2] == b
        {
            let start = i;
            i += 3;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += if bytes[i + 1].is_ascii() { 2 } else { 1 };
                    continue;
                }
                if i + 2 < len && bytes[i] == b && bytes[i + 1] == b && bytes[i + 2] == b {
                    i += 3;
                    break;
                }
                i += 1;
            }
            push_span(&mut out, start..i, p.string);
            continue;
        }

        // Rust lifetimes (`'a`, `'static`) vs char literals (`'x'`, `'\n'`)
        if b == b'\'' && lang == Lang::Rust {
            let start = i;
            if i + 2 < len && bytes[i + 1] == b'\\' {
                let end = scan_quoted(bytes, i, b'\'', true);
                push_span(&mut out, start..end, p.string);
                i = end;
                continue;
            }
            if let Some(ch) = code.get(i + 1..).and_then(|s| s.chars().next()) {
                let after = i + 1 + ch.len_utf8();
                if after < len && bytes[after] == b'\'' {
                    push_span(&mut out, start..after + 1, p.string);
                    i = after + 1;
                    continue;
                }
            }
            if i + 1 < len && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_') {
                i += 2;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                push_span(&mut out, start..i, p.type_name);
                continue;
            }
            i += 1;
            continue;
        }

        // Strings: `"..."`, `'...'`, backtick template/raw strings (JS/TS/Go/Shell)
        if b == b'"'
            || b == b'\''
            || (b == b'`' && matches!(lang, Lang::JsTs | Lang::Go | Lang::Shell | Lang::Sql))
        {
            let start = i;
            let multiline = b == b'`';
            i = if multiline {
                scan_multiline_quoted(bytes, i, b, b != b'`' || lang == Lang::JsTs)
            } else {
                scan_quoted(bytes, i, b, lang != Lang::Sql)
            };
            push_span(&mut out, start..i, p.string);
            continue;
        }

        // Numeric literals
        if b.is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
        {
            let start = i;
            i = scan_number(bytes, i);
            push_span(&mut out, start..i, p.number);
            continue;
        }

        // Identifiers, keywords, booleans, types, macros, function calls
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &code[start..i];

            // Rust raw string prefix `r#"..."#` / `b"..."`
            if lang == Lang::Rust
                && matches!(word, "r" | "b" | "br" | "rb" | "c")
                && i < len
                && (bytes[i] == b'"' || bytes[i] == b'#')
            {
                let mut hashes = 0usize;
                let mut j = i;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    if hashes == 0 {
                        i = scan_quoted(bytes, j, b'"', word != "r");
                    } else {
                        i = scan_rust_raw_string(bytes, j + 1, hashes);
                    }
                    push_span(&mut out, start..i, p.string);
                    continue;
                }
            }

            // Python string prefixes `f"..."`, `r"..."`, `b"..."`, `fr"..."`
            if lang == Lang::Python
                && matches!(
                    word,
                    "f" | "r" | "b" | "u" | "fr" | "rf" | "br" | "rb" | "F" | "R" | "B"
                )
                && i < len
                && (bytes[i] == b'"' || bytes[i] == b'\'')
            {
                let quote = bytes[i];
                if i + 2 < len && bytes[i + 1] == quote && bytes[i + 2] == quote {
                    let mut j = i + 3;
                    while j < len {
                        if bytes[j] == b'\\' && j + 1 < len {
                            j += if bytes[j + 1].is_ascii() { 2 } else { 1 };
                            continue;
                        }
                        if j + 2 < len
                            && bytes[j] == quote
                            && bytes[j + 1] == quote
                            && bytes[j + 2] == quote
                        {
                            j += 3;
                            break;
                        }
                        j += 1;
                    }
                    i = j;
                } else {
                    i = scan_quoted(bytes, i, quote, true);
                }
                push_span(&mut out, start..i, p.string);
                continue;
            }

            // Rust macro invocation `name!`
            if lang == Lang::Rust
                && i < len
                && bytes[i] == b'!'
                && !(i + 1 < len && bytes[i + 1] == b'=')
            {
                i += 1;
                push_span(&mut out, start..i, p.function);
                continue;
            }

            if let Some(style) = classify_word(lang, word, bytes, i, p) {
                push_span(&mut out, start..i, Some(style));
            }
            continue;
        }

        // Common operators (`->`, `=>`, `::`, `==`, `!=`, `<=`, `>=`, `&&`, `||`)
        if matches!(
            b,
            b'=' | b'+' | b'-' | b'*' | b'/' | b'%' | b'<' | b'>' | b'!' | b'&' | b'|' | b'^'
        ) {
            let start = i;
            i += 1;
            if i < len && matches!(bytes[i], b'=' | b'>' | b'&' | b'|' | b'<' | b':') {
                i += 1;
            }
            push_span(&mut out, start..i, p.operator);
            continue;
        }

        i += utf8_step(code, i);
    }

    out
}

#[inline]
fn classify_word(
    lang: Lang,
    word: &str,
    bytes: &[u8],
    end: usize,
    p: &SyntaxPalette,
) -> Option<HighlightStyle> {
    if is_boolean(lang, word) {
        return p.boolean;
    }
    if is_special_var(lang, word) {
        return p.special_var;
    }
    if is_keyword(lang, word) {
        return p.keyword;
    }
    if is_primitive_type(lang, word) {
        return p.type_name;
    }
    // Function call `foo(` (skip whitespace only on same line).
    let mut look = end;
    while look < bytes.len() && bytes[look] == b' ' {
        look += 1;
    }
    if look < bytes.len() && bytes[look] == b'(' {
        return p.function;
    }
    // ALL_CAPS constants (at least 2 chars, containing at least one ASCII uppercase).
    let wb = word.as_bytes();
    if wb.len() >= 2
        && wb[0].is_ascii_uppercase()
        && wb
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
        && wb.iter().any(u8::is_ascii_uppercase)
    {
        return p.constant;
    }
    // PascalCase types (`HashMap`, `Option`, `Result`, `Response`, ...).
    if wb.len() >= 2 && wb[0].is_ascii_uppercase() && wb.iter().any(u8::is_ascii_lowercase) {
        return p.type_name;
    }
    None
}

#[inline]
fn is_boolean(lang: Lang, word: &str) -> bool {
    match lang {
        Lang::Python => matches!(word, "True" | "False" | "None"),
        Lang::Sql => {
            word.eq_ignore_ascii_case("true")
                || word.eq_ignore_ascii_case("false")
                || word.eq_ignore_ascii_case("null")
        }
        _ => matches!(
            word,
            "true" | "false" | "null" | "nil" | "undefined" | "NaN"
        ),
    }
}

#[inline]
fn is_special_var(lang: Lang, word: &str) -> bool {
    match lang {
        Lang::Rust => matches!(word, "self" | "Self" | "super" | "crate"),
        Lang::Python => matches!(word, "self" | "cls"),
        Lang::JsTs | Lang::CFamily => matches!(word, "this" | "super"),
        _ => false,
    }
}

#[inline]
fn is_primitive_type(lang: Lang, word: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            word,
            "bool"
                | "char"
                | "str"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "f32"
                | "f64"
        ),
        Lang::JsTs => matches!(
            word,
            "string"
                | "number"
                | "boolean"
                | "void"
                | "never"
                | "unknown"
                | "any"
                | "bigint"
                | "symbol"
                | "object"
        ),
        Lang::Go => matches!(
            word,
            "bool"
                | "byte"
                | "rune"
                | "string"
                | "error"
                | "any"
                | "int"
                | "int8"
                | "int16"
                | "int32"
                | "int64"
                | "uint"
                | "uint8"
                | "uint16"
                | "uint32"
                | "uint64"
                | "uintptr"
                | "float32"
                | "float64"
        ),
        Lang::CFamily => matches!(
            word,
            "void"
                | "bool"
                | "char"
                | "short"
                | "int"
                | "long"
                | "float"
                | "double"
                | "signed"
                | "unsigned"
                | "size_t"
                | "uint8_t"
                | "uint16_t"
                | "uint32_t"
                | "uint64_t"
                | "int8_t"
                | "int16_t"
                | "int32_t"
                | "int64_t"
                | "string"
                | "byte"
                | "decimal"
        ),
        Lang::Python => matches!(
            word,
            "int"
                | "str"
                | "float"
                | "bool"
                | "bytes"
                | "list"
                | "dict"
                | "set"
                | "tuple"
                | "object"
        ),
        _ => false,
    }
}

fn is_keyword(lang: Lang, word: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            word,
            "as" | "async"
                | "await"
                | "break"
                | "const"
                | "continue"
                | "dyn"
                | "else"
                | "enum"
                | "extern"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "static"
                | "struct"
                | "trait"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
        ),
        Lang::JsTs => matches!(
            word,
            "as" | "async"
                | "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "debugger"
                | "declare"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "finally"
                | "for"
                | "from"
                | "function"
                | "get"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "infer"
                | "instanceof"
                | "interface"
                | "is"
                | "keyof"
                | "let"
                | "namespace"
                | "new"
                | "of"
                | "override"
                | "private"
                | "protected"
                | "public"
                | "readonly"
                | "return"
                | "satisfies"
                | "set"
                | "static"
                | "switch"
                | "throw"
                | "try"
                | "type"
                | "typeof"
                | "var"
                | "void"
                | "while"
                | "with"
                | "yield"
        ),
        Lang::Python => matches!(
            word,
            "and"
                | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "case"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "match"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "try"
                | "while"
                | "with"
                | "yield"
        ),
        Lang::Sql => {
            if word.len() > 12 {
                return false;
            }
            let mut buf = [0u8; 12];
            for (dst, &src) in buf.iter_mut().zip(word.as_bytes()) {
                *dst = src.to_ascii_uppercase();
            }
            let upper = std::str::from_utf8(&buf[..word.len()]).unwrap_or("");
            matches!(
                upper,
                "SELECT"
                    | "FROM"
                    | "WHERE"
                    | "JOIN"
                    | "LEFT"
                    | "RIGHT"
                    | "INNER"
                    | "OUTER"
                    | "FULL"
                    | "CROSS"
                    | "ON"
                    | "AS"
                    | "AND"
                    | "OR"
                    | "NOT"
                    | "IN"
                    | "IS"
                    | "LIKE"
                    | "ILIKE"
                    | "BETWEEN"
                    | "EXISTS"
                    | "CASE"
                    | "WHEN"
                    | "THEN"
                    | "ELSE"
                    | "END"
                    | "GROUP"
                    | "BY"
                    | "ORDER"
                    | "ASC"
                    | "DESC"
                    | "HAVING"
                    | "LIMIT"
                    | "OFFSET"
                    | "DISTINCT"
                    | "UNION"
                    | "ALL"
                    | "INSERT"
                    | "INTO"
                    | "VALUES"
                    | "UPDATE"
                    | "SET"
                    | "DELETE"
                    | "CREATE"
                    | "ALTER"
                    | "DROP"
                    | "TABLE"
                    | "INDEX"
                    | "VIEW"
                    | "WITH"
                    | "RECURSIVE"
                    | "RETURNING"
                    | "PRIMARY"
                    | "KEY"
                    | "FOREIGN"
                    | "REFERENCES"
                    | "UNIQUE"
                    | "DEFAULT"
                    | "CHECK"
                    | "CONSTRAINT"
                    | "BEGIN"
                    | "COMMIT"
                    | "ROLLBACK"
                    | "EXPLAIN"
                    | "ANALYZE"
                    | "OVER"
                    | "PARTITION"
                    | "WINDOW"
                    | "COALESCE"
                    | "CAST"
            )
        }
        Lang::Go => matches!(
            word,
            "break"
                | "case"
                | "chan"
                | "const"
                | "continue"
                | "default"
                | "defer"
                | "else"
                | "fallthrough"
                | "for"
                | "func"
                | "go"
                | "goto"
                | "if"
                | "import"
                | "interface"
                | "map"
                | "package"
                | "range"
                | "return"
                | "select"
                | "struct"
                | "switch"
                | "type"
                | "var"
        ),
        Lang::CFamily => matches!(
            word,
            "abstract"
                | "as"
                | "async"
                | "auto"
                | "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "constexpr"
                | "continue"
                | "default"
                | "defer"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "explicit"
                | "export"
                | "extends"
                | "extern"
                | "final"
                | "finally"
                | "fn"
                | "for"
                | "func"
                | "goto"
                | "guard"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "inline"
                | "interface"
                | "internal"
                | "is"
                | "let"
                | "mut"
                | "namespace"
                | "new"
                | "noexcept"
                | "nullptr"
                | "operator"
                | "override"
                | "package"
                | "private"
                | "protected"
                | "protocol"
                | "pub"
                | "public"
                | "record"
                | "return"
                | "sealed"
                | "sizeof"
                | "static"
                | "struct"
                | "switch"
                | "template"
                | "throw"
                | "throws"
                | "try"
                | "typedef"
                | "typename"
                | "union"
                | "using"
                | "val"
                | "var"
                | "virtual"
                | "volatile"
                | "when"
                | "where"
                | "while"
        ),
        Lang::Shell => matches!(
            word,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "for"
                | "in"
                | "do"
                | "done"
                | "while"
                | "until"
                | "case"
                | "esac"
                | "function"
                | "return"
                | "export"
                | "local"
                | "readonly"
                | "set"
                | "unset"
                | "shift"
                | "exit"
                | "source"
                | "FROM"
                | "RUN"
                | "COPY"
                | "ADD"
                | "WORKDIR"
                | "ENV"
                | "ARG"
                | "EXPOSE"
                | "CMD"
                | "ENTRYPOINT"
                | "USER"
                | "VOLUME"
                | "LABEL"
        ),
        Lang::ScriptHash | Lang::Generic => matches!(
            word,
            "and"
                | "as"
                | "async"
                | "await"
                | "begin"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "def"
                | "default"
                | "do"
                | "elif"
                | "else"
                | "elsif"
                | "end"
                | "ensure"
                | "enum"
                | "export"
                | "fn"
                | "for"
                | "from"
                | "func"
                | "function"
                | "if"
                | "impl"
                | "import"
                | "in"
                | "interface"
                | "let"
                | "local"
                | "loop"
                | "match"
                | "mod"
                | "module"
                | "mut"
                | "new"
                | "not"
                | "or"
                | "package"
                | "pub"
                | "public"
                | "private"
                | "raise"
                | "require"
                | "rescue"
                | "return"
                | "static"
                | "struct"
                | "switch"
                | "then"
                | "throw"
                | "trait"
                | "try"
                | "type"
                | "unless"
                | "until"
                | "use"
                | "var"
                | "when"
                | "where"
                | "while"
                | "with"
                | "yield"
        ),
        Lang::Plain | Lang::Json | Lang::YamlToml | Lang::Markup | Lang::Css | Lang::Diff => false,
    }
}

#[inline]
fn scan_to_eol(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

#[inline]
fn scan_block_comment(bytes: &[u8], mut i: usize, allow_nested: bool) -> usize {
    let mut depth = 1usize;
    while i + 1 < bytes.len() {
        if allow_nested && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
            continue;
        }
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
            continue;
        }
        i += 1;
    }
    bytes.len()
}

#[inline]
fn scan_quoted(bytes: &[u8], start: usize, quote: u8, backslash_escapes: bool) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            return i;
        }
        if backslash_escapes && b == b'\\' && i + 1 < bytes.len() {
            i += if bytes[i + 1].is_ascii() { 2 } else { 1 };
            continue;
        }
        if b == quote {
            // SQL doubled-quote escape (`''`).
            if !backslash_escapes && i + 1 < bytes.len() && bytes[i + 1] == quote {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

#[inline]
fn scan_multiline_quoted(bytes: &[u8], start: usize, quote: u8, backslash_escapes: bool) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if backslash_escapes && b == b'\\' && i + 1 < bytes.len() {
            i += if bytes[i + 1].is_ascii() { 2 } else { 1 };
            continue;
        }
        if b == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

#[inline]
fn scan_rust_raw_string(bytes: &[u8], mut i: usize, hashes: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut h = 0;
            while h < hashes && i + 1 + h < bytes.len() && bytes[i + 1 + h] == b'#' {
                h += 1;
            }
            if h == hashes {
                return i + 1 + hashes;
            }
        }
        i += 1;
    }
    bytes.len()
}

#[inline]
fn scan_number(bytes: &[u8], mut i: usize) -> usize {
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
    }
    if i + 1 < bytes.len()
        && bytes[i] == b'0'
        && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
    {
        i += 2;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let mut j = i + 1;
        if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
            j += 1;
        }
        if j < bytes.len() && bytes[j].is_ascii_digit() {
            i = j + 1;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
        }
    }
    // Optional numeric type suffix (e.g. `42u64`, `1.5f32`, `10n`).
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i
}

#[inline]
fn utf8_step(s: &str, idx: usize) -> usize {
    let b = s.as_bytes()[idx];
    if b.is_ascii() {
        1
    } else {
        s.get(idx..)
            .and_then(|rest| rest.chars().next())
            .map_or(1, char::len_utf8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_spans(code: &str, spans: &[(Range<usize>, HighlightStyle)]) {
        let mut prev_end = 0;
        for (range, _) in spans {
            assert!(
                range.start < range.end && range.end <= code.len(),
                "invalid range {range:?} for len {}",
                code.len()
            );
            assert!(
                code.is_char_boundary(range.start) && code.is_char_boundary(range.end),
                "non-UTF8 boundary {range:?}"
            );
            assert!(
                range.start >= prev_end,
                "overlapping or unsorted range {range:?} after {prev_end}"
            );
            prev_end = range.end;
        }
    }

    #[test]
    fn highlights_common_languages_with_valid_sorted_utf8_ranges() {
        let theme = HighlightTheme::default_dark();
        let hl = shared_code_block_highlighter(&theme);
        let cases = [
            (
                "rust",
                "/// Doc comment — café\n#[derive(Debug)]\npub fn main<'a>(x: &'a str) -> usize {\n    let s = r#\"hello \"world\"\"#;\n    println!(\"{s}\");\n    42usize\n}\n",
            ),
            (
                "typescript",
                "/* Multi-line\n * comment */\nexport async function fetchItem<T>(id: number): Promise<T | null> {\n  const label = `item-${id}`;\n  return id > 0 ? await load(label) : null;\n}\n",
            ),
            (
                "python",
                "@cache\ndef parse(text: str) -> dict:\n    \"\"\"Docstring\"\"\"\n    # comment — 日本語\n    return {\"ok\": True, \"n\": 0x10}\n",
            ),
            (
                "sql",
                "-- query\nSELECT id, name FROM users WHERE active = TRUE AND score >= 99.5;\n",
            ),
            (
                "json",
                "{\"name\": \"shale\", \"count\": 42, \"ok\": true, \"extra\": null}\n",
            ),
            (
                "html",
                "<!-- banner -->\n<div class=\"card\" data-id=\"1\">Hello</div>\n",
            ),
            ("diff", "@@ -1,2 +1,2 @@\n-old line\n+new line\n"),
        ];

        for (lang, code) in cases {
            let block = CodeBlock::from_code(code, Some(lang));
            let spans = hl(&block);
            assert!(!spans.is_empty(), "expected highlights for {lang}");
            assert_valid_spans(code, &spans);
        }
    }

    #[test]
    fn handles_plain_text_and_unclosed_streaming_tokens_without_panicking() {
        let theme = HighlightTheme::default_light();
        let hl = shared_code_block_highlighter(&theme);

        let plain = CodeBlock::from_code("fn main() {}", Some("plaintext"));
        assert!(hl(&plain).is_empty());

        let unclosed_str = "let x = \"unterminated emoji 🚀";
        let spans = hl(&CodeBlock::from_code(unclosed_str, Some("rust")));
        assert_valid_spans(unclosed_str, &spans);

        let unclosed_comment = "/* open block comment 日本語";
        let spans = hl(&CodeBlock::from_code(unclosed_comment, Some("ts")));
        assert_valid_spans(unclosed_comment, &spans);
    }

    #[test]
    fn reuses_arc_for_same_theme_pointer() {
        let dark = HighlightTheme::default_dark();
        let light = HighlightTheme::default_light();
        let a = shared_code_block_highlighter(&dark);
        let b = shared_code_block_highlighter(&dark);
        let c = shared_code_block_highlighter(&light);
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));
    }

    #[test]
    fn highlights_nested_rust_block_comments() {
        let theme = HighlightTheme::default_dark();
        let hl = shared_code_block_highlighter(&theme);

        let rust_code = "/* outer /* inner */ still comment */ let x = 1;";
        let rust_spans = hl(&CodeBlock::from_code(rust_code, Some("rust")));
        assert_valid_spans(rust_code, &rust_spans);
        let comment_end = "/* outer /* inner */ still comment */".len();
        assert_eq!(
            rust_spans.first().map(|(r, _)| r.clone()),
            Some(0..comment_end),
            "Rust nested block comment must span through the matching outer */"
        );
        let let_start = comment_end + 1;
        assert_eq!(
            rust_spans.get(1).map(|(r, _)| r.clone()),
            Some(let_start..let_start + 3),
            "`let` after closed nested Rust block comment must highlight as keyword"
        );

        let unclosed_nested = "/* outer /* inner */ still open 日本語";
        let unclosed_spans = hl(&CodeBlock::from_code(unclosed_nested, Some("rust")));
        assert_valid_spans(unclosed_nested, &unclosed_spans);
        assert_eq!(
            unclosed_spans.first().map(|(r, _)| r.clone()),
            Some(0..unclosed_nested.len())
        );

        // Non-Rust languages (e.g. TypeScript) still close at the first `*/`.
        let ts_code = "/* outer /* inner */ let x = 1;";
        let ts_spans = hl(&CodeBlock::from_code(ts_code, Some("ts")));
        assert_valid_spans(ts_code, &ts_spans);
        let ts_comment_end = "/* outer /* inner */".len();
        assert_eq!(
            ts_spans.first().map(|(r, _)| r.clone()),
            Some(0..ts_comment_end),
            "non-Rust block comment must close at the first */"
        );
    }
}
