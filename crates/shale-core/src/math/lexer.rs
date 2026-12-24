//! Splits the source of a formula into tokens.

use super::ast::MAX_MATH_TOKENS;

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Token {
    Command(String),
    Number(String),
    Ident(String),
    Operator(String),
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Caret,
    Underscore,
    Ampersand,
    DoubleBackslash,
    RawTextArg(String),
}

pub(super) fn tokenize(input: &str) -> (Vec<Token>, bool) {
    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();
    let mut truncated = false;

    while let Some((idx, ch)) = chars.next() {
        if tokens.len() >= MAX_MATH_TOKENS {
            truncated = true;
            break;
        }

        if ch.is_whitespace() {
            continue;
        }

        match ch {
            '{' => tokens.push(Token::LBrace),
            '}' => tokens.push(Token::RBrace),
            '[' => tokens.push(Token::LBracket),
            ']' => tokens.push(Token::RBracket),
            '^' => tokens.push(Token::Caret),
            '_' => tokens.push(Token::Underscore),
            '&' => tokens.push(Token::Ampersand),
            '\\' => {
                let Some(&(_, next_ch)) = chars.peek() else {
                    tokens.push(Token::Operator("\\".to_owned()));
                    continue;
                };
                if next_ch == '\\' {
                    chars.next();
                    tokens.push(Token::DoubleBackslash);
                } else if next_ch.is_ascii_alphabetic() {
                    let cmd_start = idx + 1;
                    let mut cmd_end = cmd_start;
                    while let Some(&(c_idx, c)) = chars.peek() {
                        if c.is_ascii_alphabetic() {
                            cmd_end = c_idx + c.len_utf8();
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    let name = input.get(cmd_start..cmd_end).unwrap_or("").to_owned();
                    let is_text_cmd = matches!(
                        name.as_str(),
                        "text" | "textrm" | "textbf" | "textit" | "operatorname" | "tag"
                    );
                    let is_tag = name == "tag";
                    tokens.push(Token::Command(name));
                    if is_tag && matches!(chars.peek(), Some(&(_, '*'))) {
                        chars.next();
                        tokens.push(Token::Operator("*".to_owned()));
                    }

                    // For `\text{...}` preserve spaces verbatim inside the braced argument.
                    if is_text_cmd {
                        while let Some(&(_, ws)) = chars.peek() {
                            if ws.is_whitespace() {
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        if matches!(chars.peek(), Some(&(_, '{'))) {
                            let group_start = chars.clone();
                            chars.next(); // consume '{'
                            let mut depth = 1usize;
                            let mut buf = String::new();
                            let mut has_command = false;
                            for (_, tc) in chars.by_ref() {
                                if is_tag && tc == '\\' {
                                    has_command = true;
                                    break;
                                } else if tc == '{' {
                                    depth += 1;
                                    buf.push(tc);
                                } else if tc == '}' {
                                    depth -= 1;
                                    if depth == 0 {
                                        break;
                                    }
                                    buf.push(tc);
                                } else {
                                    buf.push(tc);
                                }
                            }
                            if has_command {
                                // `\tag{$\ast$}` holds math, so lex the group normally.
                                chars = group_start;
                            } else {
                                tokens.push(Token::RawTextArg(buf));
                            }
                        }
                    }
                } else {
                    // Single-character symbol command like `\,`, `\;`, `\{`, `\}`, `\$`, `\|`, `\ `.
                    chars.next();
                    tokens.push(Token::Command(next_ch.to_string()));
                }
            }
            '0'..='9' => {
                let start = idx;
                let mut end = idx + ch.len_utf8();
                let mut saw_dot = false;
                while let Some(&(c_idx, c)) = chars.peek() {
                    if c.is_ascii_digit() {
                        end = c_idx + c.len_utf8();
                        chars.next();
                    } else if c == '.' && !saw_dot {
                        saw_dot = true;
                        end = c_idx + c.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(Token::Number(
                    input.get(start..end).unwrap_or("").to_owned(),
                ));
            }
            c if is_math_operator_char(c) => {
                let rendered = if c == '-' {
                    "−".to_owned()
                } else {
                    c.to_string()
                };
                tokens.push(Token::Operator(rendered));
            }
            c => {
                tokens.push(Token::Ident(c.to_string()));
            }
        }
    }

    (tokens, truncated)
}

fn is_math_operator_char(c: char) -> bool {
    matches!(
        c,
        '+' | '-' | '=' | '<' | '>' | '*' | '/' | '!' | ',' | ';' | ':' | '(' | ')' | '|' | '\''
    )
}
