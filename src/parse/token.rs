//! Lexer. Keywords are case-insensitive. `_` is the wildcard, not a name.
//!
//! `--` runs to the end of the line. `/* */` does not nest. Text is double-quoted.
//! `X'…'` is hex bytes. An integer is unsigned digits; a negative value is unary minus.

use crate::error::{Error, ErrorKind, Result};

/// One lexical token. `line` and `column` are 1-based.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) kind: TokenKind,
    pub(crate) line: u32,
    pub(crate) column: u32,
}

/// Punctuation, literals, names, and keywords.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TokenKind {
    /// Identifier that is not a keyword. The single character `_` is [`TokenKind::Wild`].
    Ident(String),
    /// Case-insensitive keyword.
    Kw(Kw),
    /// Unsigned integer that fits in `u64`.
    Int(u64),
    /// `digits.digits`. Both sides are required. `1.` stays an integer and a dot.
    Dec {
        /// Unscaled integer.
        minor: i128,
        /// Smallest precision that holds `minor` at `scale`.
        precision: u8,
        /// Digits after the point.
        scale: u8,
    },
    /// Decoded text literal.
    Text(String),
    /// Decoded `X'…'` bytes.
    Bytes(Vec<u8>),
    /// `_`.
    Wild,
    Dot,
    Comma,
    Colon,
    ColonColon,
    ColonEq,
    Semi,
    LParen,
    RParen,
    LBrace,
    RBrace,
    Lt,
    Gt,
    Le,
    Ge,
    Ne,
    Eq,
    Plus,
    Minus,
    Star,
    Slash,
    Concat,
    Dollar,
    Eof,
}

/// Keywords. The spelling here is the canonical uppercase word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kw {
    All,
    And,
    As,
    Bool,
    But,
    By,
    Bytes,
    Case,
    Cast,
    Check,
    Constraint,
    Count,
    Database,
    Dec,
    Delete,
    Distinct,
    Drop,
    Else,
    End,
    Eq,
    Exists,
    Explain,
    Extend,
    False,
    Group,
    If,
    Index,
    Insert,
    Int,
    Intersect,
    Is,
    Join,
    Key,
    Matching,
    Max,
    Min,
    Minus,
    Ne,
    Not,
    On,
    Operator,
    Or,
    Possrep,
    Relation,
    Rename,
    Returns,
    Set,
    Sort,
    StartsWith,
    Subset,
    SubsetOf,
    Sum,
    Summarize,
    Superset,
    SupersetOf,
    Sys,
    TableDee,
    TableDum,
    TClose,
    Text,
    The,
    Then,
    Times,
    To,
    Top,
    True,
    Tuple,
    Type,
    Ungroup,
    Union,
    Unwrap,
    Update,
    UserVersion,
    View,
    When,
    Where,
    With,
    Wrap,
}

impl Kw {
    /// Canonical type name for a built-in keyword. `INT` is `Int`.
    pub(crate) fn builtin_type(self) -> Option<&'static str> {
        match self {
            Self::Bool => Some("Bool"),
            Self::Int => Some("Int"),
            Self::Text => Some("Text"),
            Self::Bytes => Some("Bytes"),
            _ => None,
        }
    }

    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "ALL" => Self::All,
            "AND" => Self::And,
            "AS" => Self::As,
            "BOOL" => Self::Bool,
            "BUT" => Self::But,
            "BY" => Self::By,
            "BYTES" => Self::Bytes,
            "CASE" => Self::Case,
            "CAST" => Self::Cast,
            "CHECK" => Self::Check,
            "CONSTRAINT" => Self::Constraint,
            "COUNT" => Self::Count,
            "DATABASE" => Self::Database,
            "DEC" => Self::Dec,
            "DELETE" => Self::Delete,
            "DISTINCT" => Self::Distinct,
            "DROP" => Self::Drop,
            "ELSE" => Self::Else,
            "END" => Self::End,
            "EQ" => Self::Eq,
            "EXISTS" => Self::Exists,
            "EXPLAIN" => Self::Explain,
            "EXTEND" => Self::Extend,
            "FALSE" => Self::False,
            "GROUP" => Self::Group,
            "IF" => Self::If,
            "INDEX" => Self::Index,
            "INSERT" => Self::Insert,
            "INT" => Self::Int,
            "INTERSECT" => Self::Intersect,
            "IS" => Self::Is,
            "JOIN" => Self::Join,
            "KEY" => Self::Key,
            "MATCHING" => Self::Matching,
            "MAX" => Self::Max,
            "MIN" => Self::Min,
            "MINUS" => Self::Minus,
            "NE" => Self::Ne,
            "NOT" => Self::Not,
            "ON" => Self::On,
            "OPERATOR" => Self::Operator,
            "OR" => Self::Or,
            "POSSREP" => Self::Possrep,
            "RELATION" => Self::Relation,
            "RENAME" => Self::Rename,
            "RETURNS" => Self::Returns,
            "SET" => Self::Set,
            "SORT" => Self::Sort,
            "STARTS_WITH" => Self::StartsWith,
            "SUBSET" => Self::Subset,
            "SUBSET_OF" => Self::SubsetOf,
            "SUM" => Self::Sum,
            "SUMMARIZE" => Self::Summarize,
            "SUPERSET" => Self::Superset,
            "SUPERSET_OF" => Self::SupersetOf,
            "SYS" => Self::Sys,
            "TABLE_DEE" => Self::TableDee,
            "TABLE_DUM" => Self::TableDum,
            "TCLOSE" => Self::TClose,
            "TEXT" => Self::Text,
            "THE" => Self::The,
            "THEN" => Self::Then,
            "TIMES" => Self::Times,
            "TO" => Self::To,
            "TOP" => Self::Top,
            "TRUE" => Self::True,
            "TUPLE" => Self::Tuple,
            "TYPE" => Self::Type,
            "UNGROUP" => Self::Ungroup,
            "UNION" => Self::Union,
            "UNWRAP" => Self::Unwrap,
            "UPDATE" => Self::Update,
            "USER_VERSION" => Self::UserVersion,
            "VIEW" => Self::View,
            "WHEN" => Self::When,
            "WHERE" => Self::Where,
            "WITH" => Self::With,
            "WRAP" => Self::Wrap,
            _ => return None,
        })
    }
}

impl TokenKind {
    pub(crate) fn is_cmp(&self) -> bool {
        matches!(
            self,
            Self::Eq | Self::Ne | Self::Lt | Self::Le | Self::Gt | Self::Ge
        )
    }

    pub(crate) fn is_rel_cmp_kw(&self) -> bool {
        matches!(
            self,
            Self::Kw(Kw::Eq | Kw::Ne | Kw::Subset | Kw::SubsetOf | Kw::Superset | Kw::SupersetOf)
        )
    }
}

/// Scanner over a UTF-8 script.
#[derive(Clone, Debug)]
pub(crate) struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    line: u32,
    column: u32,
}

impl<'a> Lexer<'a> {
    pub(crate) fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            line: 1,
            column: 1,
        }
    }

    pub(crate) fn checkpoint(&self) -> (usize, u32, u32) {
        (self.pos, self.line, self.column)
    }

    pub(crate) fn restore_at(&mut self, point: (usize, u32, u32)) {
        self.pos = point.0;
        self.line = point.1;
        self.column = point.2;
    }

    pub(crate) fn next_token(&mut self) -> Result<Token> {
        self.skip_ignored()?;
        let line = self.line;
        let column = self.column;
        let Some(ch) = self.peek_char() else {
            return Ok(Token {
                kind: TokenKind::Eof,
                line,
                column,
            });
        };
        let kind = self.lex_kind(ch)?;
        Ok(Token { kind, line, column })
    }

    fn lex_kind(&mut self, ch: char) -> Result<TokenKind> {
        if ch == 'X' || ch == 'x' {
            let bytes = self.src.as_bytes();
            if self.pos + 1 < bytes.len() && bytes[self.pos + 1] == b'\'' {
                return self.lex_bytes();
            }
        }
        if ch == '"' {
            return self.lex_text();
        }
        if ch == '`' {
            return self.lex_quoted_ident();
        }
        if ch.is_ascii_digit() {
            return self.lex_int();
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            return Ok(self.lex_word());
        }
        self.bump_char();
        match ch {
            '.' => Ok(TokenKind::Dot),
            ',' => Ok(TokenKind::Comma),
            ';' => Ok(TokenKind::Semi),
            '(' => Ok(TokenKind::LParen),
            ')' => Ok(TokenKind::RParen),
            '{' => Ok(TokenKind::LBrace),
            '}' => Ok(TokenKind::RBrace),
            '+' => Ok(TokenKind::Plus),
            '*' => Ok(TokenKind::Star),
            '/' => Ok(TokenKind::Slash),
            '$' => Ok(TokenKind::Dollar),
            ':' => Ok(self.lex_colon()),
            '<' => Ok(self.lex_lt()),
            '>' => Ok(self.lex_gt()),
            '|' => self.lex_concat(),
            '=' => Ok(TokenKind::Eq),
            '-' => Ok(TokenKind::Minus),
            other => Err(self.error_at(
                self.line,
                self.column.saturating_sub(1).max(1),
                format!("unexpected character {other:?}"),
            )),
        }
    }

    fn lex_colon(&mut self) -> TokenKind {
        if self.eat_char(':') {
            TokenKind::ColonColon
        } else if self.eat_char('=') {
            TokenKind::ColonEq
        } else {
            TokenKind::Colon
        }
    }

    fn lex_lt(&mut self) -> TokenKind {
        if self.eat_char('>') {
            TokenKind::Ne
        } else if self.eat_char('=') {
            TokenKind::Le
        } else {
            TokenKind::Lt
        }
    }

    fn lex_gt(&mut self) -> TokenKind {
        if self.eat_char('=') {
            TokenKind::Ge
        } else {
            TokenKind::Gt
        }
    }

    fn lex_concat(&mut self) -> Result<TokenKind> {
        if self.eat_char('|') {
            Ok(TokenKind::Concat)
        } else {
            Err(self.error("expected `||`"))
        }
    }

    fn lex_word(&mut self) -> TokenKind {
        let start = self.pos;
        self.bump_char();
        while self
            .peek_char()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            self.bump_char();
        }
        let word = &self.src[start..self.pos];
        if word == "_" {
            return TokenKind::Wild;
        }
        let upper = word.to_ascii_uppercase();
        if let Some(kw) = Kw::parse(&upper) {
            TokenKind::Kw(kw)
        } else {
            TokenKind::Ident(word.to_owned())
        }
    }

    fn lex_quoted_ident(&mut self) -> Result<TokenKind> {
        self.bump_char();
        let start = self.pos;
        loop {
            let Some(ch) = self.peek_char() else {
                return Err(self.error("unterminated quoted identifier"));
            };
            if ch == '`' {
                break;
            }
            if ch == '\n' || ch == '\r' {
                return Err(self.error("newline in a quoted identifier"));
            }
            self.bump_char();
        }
        let word = self.src[start..self.pos].to_owned();
        self.bump_char();
        if word.is_empty() {
            return Err(self.error("empty quoted identifier"));
        }
        Ok(TokenKind::Ident(word))
    }

    fn lex_int(&mut self) -> Result<TokenKind> {
        let mut digits = String::new();
        while let Some(ch) = self.peek_char() {
            if !ch.is_ascii_digit() {
                break;
            }
            digits.push(ch);
            self.bump_char();
        }
        if digits.is_empty() {
            return Err(self.error("expected a digit"));
        }
        if self.peek_char() == Some('.') && self.second_char().is_some_and(|ch| ch.is_ascii_digit())
        {
            self.bump_char();
            let mut frac = String::new();
            while let Some(ch) = self.peek_char() {
                if !ch.is_ascii_digit() {
                    break;
                }
                frac.push(ch);
                self.bump_char();
            }
            return self.decimal_token(&digits, &frac);
        }
        let mut value: u64 = 0;
        for ch in digits.chars() {
            let digit = u64::from(ch as u8 - b'0');
            value = value
                .checked_mul(10)
                .and_then(|acc| acc.checked_add(digit))
                .ok_or_else(|| self.error("integer does not fit in u64"))?;
        }
        Ok(TokenKind::Int(value))
    }

    fn decimal_token(&self, whole: &str, frac: &str) -> Result<TokenKind> {
        let scale =
            u8::try_from(frac.len()).map_err(|_| self.error("decimal scale does not fit"))?;
        let mut minor: i128 = 0;
        for ch in whole.chars().chain(frac.chars()) {
            let digit = i128::from(ch as u8 - b'0');
            minor = minor
                .checked_mul(10)
                .and_then(|acc| acc.checked_add(digit))
                .ok_or_else(|| self.error("decimal does not fit"))?;
        }
        let precision = scale.max(digit_count(minor));
        if !(1..=38).contains(&precision) {
            return Err(self.error(format!(
                "Dec({precision}, {scale}) is outside precision 1..=38 and scale 0..=precision"
            )));
        }
        Ok(TokenKind::Dec {
            minor,
            precision,
            scale,
        })
    }

    fn lex_text(&mut self) -> Result<TokenKind> {
        self.bump_char();
        let mut out = String::new();
        loop {
            let Some(ch) = self.peek_char() else {
                return Err(self.error("unterminated text literal"));
            };
            self.bump_char();
            match ch {
                '"' => return Ok(TokenKind::Text(out)),
                '\\' => out.push(self.lex_escape()?),
                '\n' | '\r' => return Err(self.error("newline in a text literal")),
                other => out.push(other),
            }
        }
    }

    fn lex_escape(&mut self) -> Result<char> {
        let Some(ch) = self.peek_char() else {
            return Err(self.error("unterminated escape"));
        };
        self.bump_char();
        match ch {
            '\\' => Ok('\\'),
            '"' => Ok('"'),
            'n' => Ok('\n'),
            'r' => Ok('\r'),
            't' => Ok('\t'),
            'u' => self.lex_unicode_escape(),
            other => Err(self.error(format!("unknown escape `\\{other}`"))),
        }
    }

    fn lex_unicode_escape(&mut self) -> Result<char> {
        if !self.eat_char('{') {
            return Err(self.error("expected `{` after `\\u`"));
        }
        let mut value: u32 = 0;
        let mut digits = 0u32;
        loop {
            let Some(ch) = self.peek_char() else {
                return Err(self.error("unterminated unicode escape"));
            };
            if ch == '}' {
                self.bump_char();
                break;
            }
            let Some(digit) = ch.to_digit(16) else {
                return Err(self.error("unicode escape needs hex digits"));
            };
            digits += 1;
            if digits > 6 {
                return Err(self.error("unicode escape has more than 6 digits"));
            }
            value = value * 16 + digit;
            self.bump_char();
        }
        if digits == 0 {
            return Err(self.error("unicode escape needs a digit"));
        }
        char::from_u32(value).ok_or_else(|| self.error("unicode escape is not a scalar value"))
    }

    fn lex_bytes(&mut self) -> Result<TokenKind> {
        self.bump_char();
        self.bump_char();
        let mut out = Vec::new();
        let mut pending: Option<u8> = None;
        loop {
            let Some(ch) = self.peek_char() else {
                return Err(self.error("unterminated byte literal"));
            };
            if ch == '\'' {
                self.bump_char();
                if pending.is_some() {
                    return Err(self.error("byte literal has an odd number of digits"));
                }
                return Ok(TokenKind::Bytes(out));
            }
            let Some(digit) = ch.to_digit(16) else {
                return Err(self.error("byte literal needs hex digits"));
            };
            self.bump_char();
            let digit = digit as u8;
            if let Some(high) = pending.take() {
                out.push((high << 4) | digit);
            } else {
                pending = Some(digit);
            }
        }
    }

    fn skip_ignored(&mut self) -> Result<()> {
        if self.pos == 0 && self.peek_char() == Some('\u{feff}') {
            self.bump_char();
        }
        loop {
            match self.peek_char() {
                Some(ch) if ch.is_ascii_whitespace() => {
                    self.bump_char();
                }
                Some('-') if self.second_char() == Some('-') => {
                    self.bump_char();
                    self.bump_char();
                    while let Some(ch) = self.peek_char() {
                        if ch == '\n' || ch == '\r' {
                            break;
                        }
                        self.bump_char();
                    }
                }
                Some('/') if self.second_char() == Some('*') => {
                    self.bump_char();
                    self.bump_char();
                    loop {
                        let Some(ch) = self.peek_char() else {
                            return Err(self.error("unterminated block comment"));
                        };
                        self.bump_char();
                        if ch == '*' && self.eat_char('/') {
                            break;
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn second_char(&self) -> Option<char> {
        let mut chars = self.src[self.pos..].chars();
        chars.next()?;
        chars.next()
    }

    fn eat_char(&mut self, expected: char) -> bool {
        if self.peek_char() == Some(expected) {
            self.bump_char();
            true
        } else {
            false
        }
    }

    fn bump_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        match ch {
            '\n' => {
                self.line += 1;
                self.column = 1;
            }
            '\r' => {
                self.line += 1;
                self.column = 1;
                if self.peek_char() == Some('\n') {
                    self.pos += 1;
                }
            }
            _ => self.column += 1,
        }
        Some(ch)
    }

    fn error(&self, message: impl Into<String>) -> Error {
        self.error_at(self.line, self.column, message)
    }

    fn error_at(&self, line: u32, column: u32, message: impl Into<String>) -> Error {
        Error::new(ErrorKind::Parse { line, column }, message)
    }
}

fn digit_count(minor: i128) -> u8 {
    let mut n = minor.unsigned_abs();
    if n == 0 {
        return 1;
    }
    let mut count = 0u8;
    while n > 0 {
        count += 1;
        n /= 10;
    }
    count
}
