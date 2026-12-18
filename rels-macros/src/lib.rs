//! `rel!` checks a Rel script when Rust compiles the call.
//!
//! The argument is one string literal. The macro parses that text with
//! [`rels::ast::Program::parse`] and emits the same call. It does not build a
//! second syntax tree.

use proc_macro::{TokenStream, TokenTree};

const EXPECT: &str = "rel! expects a string literal";

/// Parse one Rel script literal.
///
/// A syntax error becomes `compile_error!` at the reported line and column.
/// The expansion is `rels::ast::Program::parse` of the same literal.
///
/// ```
/// let program = rels_macros::rel!(r#"
///     RELATION City { name TEXT } { KEY { name } };
/// "#);
/// assert_eq!(program.statements.len(), 1);
/// ```
///
/// ```compile_fail
/// let _program = rels_macros::rel!("RELATION City");
/// ```
#[proc_macro]
pub fn rel(input: TokenStream) -> TokenStream {
    let decoded = match string_literal(&input) {
        Ok(text) => text,
        Err(message) => return compile_error(&message),
    };
    if let Err(err) = rels::ast::Program::parse(&decoded) {
        return compile_error(&located(&err));
    }
    expand(input)
}

fn string_literal(input: &TokenStream) -> Result<String, String> {
    let mut trees = input.clone().into_iter();
    let Some(tree) = trees.next() else {
        return Err(EXPECT.to_owned());
    };
    if trees.next().is_some() {
        return Err(EXPECT.to_owned());
    }
    let TokenTree::Literal(literal) = tree else {
        return Err(EXPECT.to_owned());
    };
    decode_string_literal(&literal.to_string()).ok_or_else(|| EXPECT.to_owned())
}

fn located(err: &rels::Error) -> String {
    match err.kind {
        rels::ErrorKind::Parse { line, column } => {
            format!("line {line} column {column}: {}", err.message)
        }
        _ => err.message.clone(),
    }
}

fn compile_error(message: &str) -> TokenStream {
    format!("compile_error!(\"{}\")", escape_rust(message))
        .parse()
        .expect("compile_error tokens")
}

fn expand(input: TokenStream) -> TokenStream {
    let mut out: TokenStream = "::rels::ast::Program::parse".parse().expect("path");
    let group = proc_macro::Group::new(proc_macro::Delimiter::Parenthesis, input);
    out.extend(std::iter::once(TokenTree::Group(group)));
    let tail: TokenStream = ".unwrap_or_else(|error| ::core::panic!(\"{error}\"))"
        .parse()
        .expect("unwrap");
    out.extend(tail);
    out
}

fn escape_rust(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

/// The text of one Rust string literal, cooked or raw. Byte and C strings are rejected.
fn decode_string_literal(src: &str) -> Option<String> {
    let bytes = src.as_bytes();
    if bytes.is_empty() || bytes[0] == b'b' || bytes[0] == b'c' {
        return None;
    }
    if bytes[0] == b'r' {
        return decode_raw(&src[1..]);
    }
    decode_cooked(src)
}

fn decode_raw(src: &str) -> Option<String> {
    let hashes = src.bytes().take_while(|byte| *byte == b'#').count();
    let rest = src.get(hashes..)?;
    let body = rest.strip_prefix('"')?;
    let marker = format!("\"{}", "#".repeat(hashes));
    let end = body.find(&marker)?;
    if end + marker.len() != body.len() {
        return None;
    }
    Some(body[..end].to_owned())
}

fn decode_cooked(src: &str) -> Option<String> {
    let mut chars = src.chars().peekable();
    if chars.next() != Some('"') {
        return None;
    }
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return chars.next().is_none().then_some(out),
            '\\' => {
                if let Some(ch) = unescape(&mut chars)? {
                    out.push(ch);
                }
            }
            other => out.push(other),
        }
    }
}

/// `None` is a `\` newline continuation, which contributes no character.
fn unescape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<Option<char>> {
    match chars.next()? {
        'n' => Some(Some('\n')),
        'r' => Some(Some('\r')),
        't' => Some(Some('\t')),
        '\\' => Some(Some('\\')),
        '0' => Some(Some('\0')),
        '\'' => Some(Some('\'')),
        '"' => Some(Some('"')),
        '\n' => {
            skip_line_continuation(chars);
            Some(None)
        }
        '\r' => {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            skip_line_continuation(chars);
            Some(None)
        }
        'x' => {
            let value = (hex(chars.next()?)? << 4) | hex(chars.next()?)?;
            Some(Some(char::from_u32(value).filter(|ch| ch.is_ascii())?))
        }
        'u' => {
            if chars.next() != Some('{') {
                return None;
            }
            let mut digits = String::new();
            loop {
                let ch = chars.next()?;
                if ch == '}' {
                    break;
                }
                if digits.len() == 6 || hex(ch).is_none() {
                    return None;
                }
                digits.push(ch);
            }
            if digits.is_empty() {
                return None;
            }
            Some(Some(char::from_u32(
                u32::from_str_radix(&digits, 16).ok()?,
            )?))
        }
        _ => None,
    }
}

/// A `\` newline escape drops that newline and the following whitespace.
fn skip_line_continuation(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while matches!(chars.peek(), Some(ch) if ch.is_whitespace()) {
        chars.next();
    }
}

fn hex(ch: char) -> Option<u32> {
    ch.to_digit(16)
}

#[cfg(test)]
mod tests {
    use super::{decode_string_literal, located};

    #[test]
    fn cooked_and_raw_literals_decode_and_byte_strings_do_not() {
        assert_eq!(
            decode_string_literal(r#""a\n\"b\"""#).expect("cooked"),
            "a\n\"b\""
        );
        assert_eq!(
            decode_string_literal(r####"r#"say "hi""#"####).expect("raw"),
            "say \"hi\""
        );
        assert!(decode_string_literal(r#"b"RELATION S { id INT } { KEY { id } };""#).is_none());
        assert!(decode_string_literal("foo(\"x\")").is_none());
    }

    #[test]
    fn a_missing_semicolon_names_the_next_line() {
        let err = rels::ast::Program::parse("RELATION City\n").expect_err("parse");
        let message = located(&err);
        assert!(message.starts_with("line 2 column "), "{message}");
    }
}
