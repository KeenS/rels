//! CSV for relation values.
//!
//! The first record is the heading. Later records are tuples, in the same
//! order as the canonical literal. Columns of an export follow declaration
//! order. Import matches columns by name.
//!
//! A field that contains a comma, a quote, or a line break is quoted. A quote
//! inside a field is two quotes. `Bool` is `TRUE` or `FALSE`. `Int` is a
//! decimal integer. `Text` is the characters of the value. `Bytes` is hex.
//! `Dec` is digits, with a point when the scale is not zero. A tuple, a
//! relation, a possrep, or a sum is a Rel scalar. There is no null. An empty
//! `Text` or `Bytes` field is the empty value.

use std::collections::BTreeSet;

use crate::ast::{Literal, RelExpr, ScalarExpr, Statement, TupleLit, UnaryOp, Write};
use crate::catalog::{load_snapshot, load_type_env};
use crate::dump::value_source;
use crate::error::{Error, ErrorKind, Result};
use crate::logical::{RelKind, TypeEnv};
use crate::parse::parse_scalar;
use crate::storage::pager::Pager;
use crate::storage::vfs::Storage;
use crate::value::{Heading, Ident, RelationValue, Tuple, TypeRef, Value};

/// CSV text for `relation`. An empty heading has no columns, so it is an error.
pub(crate) fn format_relation<S: Storage>(
    pager: &mut Pager<S>,
    relation: &RelationValue,
) -> Result<String> {
    let heading = relation.heading();
    if heading.is_empty() {
        return Err(Error::type_error("a CSV relation needs an attribute"));
    }
    let env = load_type_env(pager)?;
    let mut out = String::new();
    push_record(
        &mut out,
        heading.attrs().iter().map(|attr| attr.name.as_str()),
    );
    for tuple in relation.iter() {
        out.push('\n');
        push_tuple(&mut out, &env, heading, tuple)?;
    }
    Ok(out)
}

/// `INSERT` of the data records, or `None` when the file has only a header.
///
/// The header must name each attribute of the base relation once. Column order
/// may differ from declaration order.
pub(crate) fn insert_statement<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    csv: &str,
) -> Result<Option<Statement>> {
    let records = parse_csv(csv)?;
    let heading_names = header_names(&records[0])?;
    let ident = Ident::new(name)?;
    let snap = load_snapshot(pager)?;
    let stored = snap
        .rels
        .get(&ident)
        .ok_or_else(|| Error::type_error(format!("unknown relation `{name}`")))?;
    if stored.kind != RelKind::Base {
        return Err(Error::type_error(format!("cannot assign to `{name}`")));
    }
    let heading = stored.heading.clone();
    drop(snap);
    check_header(&heading_names, &heading)?;
    if records.len() == 1 {
        return Ok(None);
    }
    let mut tuples = Vec::with_capacity(records.len() - 1);
    for (offset, record) in records.iter().skip(1).enumerate() {
        let row = row_number(offset + 1)?;
        if record.len() != heading_names.len() {
            return Err(Error::type_error(format!(
                "row {row} has {} {}; the header has {}",
                record.len(),
                field_word(record.len()),
                heading_names.len(),
            )));
        }
        let mut fields = Vec::with_capacity(heading.len());
        for attr in heading.attrs() {
            let index = heading_names
                .iter()
                .position(|column| column == attr.name.as_str())
                .ok_or_else(|| Error::new(ErrorKind::Internal("csv"), "missing column"))?;
            fields.push((
                attr.name.clone(),
                cell_expr(&attr.ty, &record[index], row, attr.name.as_str())?,
            ));
        }
        tuples.push(TupleLit { fields });
    }
    Ok(Some(Statement::Writes(vec![Write::Insert {
        target: ident,
        expr: RelExpr::Literal {
            heading: Some(heading),
            tuples,
        },
    }])))
}

fn push_tuple(out: &mut String, env: &TypeEnv, heading: &Heading, tuple: &Tuple) -> Result<()> {
    if tuple.len() != heading.len() {
        return Err(Error::new(
            ErrorKind::Internal("csv"),
            "relation tuple width does not match its heading",
        ));
    }
    let mut cells = Vec::with_capacity(heading.len());
    for (attr, value) in heading.attrs().iter().zip(tuple.values()) {
        cells.push(match flat_cell(&attr.ty, value) {
            Some(cell) => cell,
            None => value_source(env, &attr.ty, value)?,
        });
    }
    push_record(out, cells.iter().map(String::as_str));
    Ok(())
}

fn push_record<'a>(out: &mut String, fields: impl Iterator<Item = &'a str>) {
    for (index, field) in fields.enumerate() {
        if index > 0 {
            out.push(',');
        }
        push_field(out, field);
    }
}

fn push_field(out: &mut String, field: &str) {
    if field.contains(['"', ',', '\n', '\r']) {
        out.push('"');
        for ch in field.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(field);
    }
}

fn flat_cell(ty: &TypeRef, value: &Value) -> Option<String> {
    match (ty, value) {
        (TypeRef::Named { name, args }, Value::Bool(value))
            if args.is_empty() && name.as_str() == "Bool" =>
        {
            Some(if *value { "TRUE" } else { "FALSE" }.to_owned())
        }
        (TypeRef::Named { name, args }, Value::Int(value))
            if args.is_empty() && name.as_str() == "Int" =>
        {
            Some(value.to_string())
        }
        (TypeRef::Named { name, args }, Value::Text(value))
            if args.is_empty() && name.as_str() == "Text" =>
        {
            Some(value.clone())
        }
        (TypeRef::Named { name, args }, Value::Bytes(value))
            if args.is_empty() && name.as_str() == "Bytes" =>
        {
            Some(hex_encode(value))
        }
        (
            TypeRef::Dec { precision, scale },
            Value::Dec {
                minor,
                precision: got_precision,
                scale: got_scale,
            },
        ) if precision == got_precision && scale == got_scale => Some(format_dec(*minor, *scale)),
        _ => None,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn format_dec(minor: i128, scale: u8) -> String {
    let mut out = String::new();
    if minor < 0 {
        out.push('-');
    }
    let digits = minor.unsigned_abs().to_string();
    let scale = usize::from(scale);
    let width = digits.len().max(scale.saturating_add(1));
    let padded = format!("{digits:0>width$}");
    let split = padded.len() - scale;
    out.push_str(&padded[..split]);
    if scale > 0 {
        out.push('.');
        out.push_str(&padded[split..]);
    }
    out
}

fn header_names(record: &[String]) -> Result<Vec<String>> {
    let mut names = Vec::with_capacity(record.len());
    let mut seen = BTreeSet::new();
    for raw in record {
        let name = raw.trim();
        if name.is_empty() {
            return Err(Error::type_error("CSV header has an empty column"));
        }
        Ident::new(name)?;
        if !seen.insert(name.to_owned()) {
            return Err(Error::type_error(format!("duplicate column `{name}`")));
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

fn check_header(names: &[String], heading: &Heading) -> Result<()> {
    for attr in heading.attrs() {
        if !names.iter().any(|name| name == attr.name.as_str()) {
            return Err(Error::type_error(format!("missing column `{}`", attr.name)));
        }
    }
    for name in names {
        let ident = Ident::new(name)?;
        if heading.get(&ident).is_none() {
            return Err(Error::type_error(format!("unknown column `{name}`")));
        }
    }
    Ok(())
}

fn cell_expr(ty: &TypeRef, cell: &str, row: u32, column: &str) -> Result<ScalarExpr> {
    match ty {
        TypeRef::Dec { precision, scale } => dec_cell(cell, *precision, *scale, row, column),
        TypeRef::Tuple(_) | TypeRef::Relation(_) => rel_cell(cell, row, column),
        TypeRef::Named { name, args } if args.is_empty() => match name.as_str() {
            "Bool" => bool_cell(cell, row, column),
            "Int" => int_cell(cell, row, column),
            "Text" => Ok(ScalarExpr::Lit(Literal::Text(cell.to_owned()))),
            "Bytes" => bytes_cell(cell, row, column),
            _ => rel_cell(cell, row, column),
        },
        TypeRef::Named { .. } => rel_cell(cell, row, column),
    }
}

fn bool_cell(cell: &str, row: u32, column: &str) -> Result<ScalarExpr> {
    let value = if cell.eq_ignore_ascii_case("TRUE") {
        true
    } else if cell.eq_ignore_ascii_case("FALSE") {
        false
    } else {
        return Err(cell_err(row, column, "expected TRUE or FALSE"));
    };
    Ok(ScalarExpr::Lit(Literal::Bool(value)))
}

fn int_cell(cell: &str, row: u32, column: &str) -> Result<ScalarExpr> {
    if !is_int_token(cell) {
        return Err(cell_err(row, column, "expected an integer"));
    }
    let value = cell
        .parse::<i64>()
        .map_err(|_| cell_err(row, column, "integer does not fit in i64"))?;
    Ok(ScalarExpr::Lit(Literal::Int(value)))
}

fn is_int_token(cell: &str) -> bool {
    let digits = cell.strip_prefix('-').unwrap_or(cell);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn bytes_cell(cell: &str, row: u32, column: &str) -> Result<ScalarExpr> {
    let hex = if let Some(rest) = cell.strip_prefix("X'").or_else(|| cell.strip_prefix("x'")) {
        let Some(inner) = rest.strip_suffix('\'') else {
            return Err(cell_err(row, column, "expected hex"));
        };
        inner
    } else {
        cell
    };
    if hex.len() % 2 != 0 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(cell_err(row, column, "expected hex"));
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let digits = hex.as_bytes();
    let mut index = 0;
    while index < digits.len() {
        let high = hex_value(digits[index]);
        let low = hex_value(digits[index + 1]);
        bytes.push((high << 4) | low);
        index += 2;
    }
    Ok(ScalarExpr::Lit(Literal::Bytes(bytes)))
}

fn hex_value(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => 0,
    }
}

fn dec_cell(cell: &str, precision: u8, scale: u8, row: u32, column: &str) -> Result<ScalarExpr> {
    let minor = parse_minor(cell, scale).map_err(|detail| cell_err(row, column, detail))?;
    Value::dec(minor, precision, scale).map_err(|err| cell_err(row, column, &err.message))?;
    dec_expr(minor, precision, scale)
}

fn parse_minor(cell: &str, scale: u8) -> std::result::Result<i128, &'static str> {
    if cell.is_empty() {
        return Err("expected a decimal");
    }
    let (negative, rest) = match cell.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, cell),
    };
    if rest.is_empty() || rest.starts_with('+') {
        return Err("expected a decimal");
    }
    let (whole, frac) = match rest.split_once('.') {
        Some((whole, frac)) => {
            if whole.is_empty() || frac.is_empty() {
                return Err("expected a decimal");
            }
            (whole, frac)
        }
        None => (rest, ""),
    };
    if !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !frac.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("expected a decimal");
    }
    let scale_len = usize::from(scale);
    let (kept, extra) = if frac.len() > scale_len {
        frac.split_at(scale_len)
    } else {
        (frac, "")
    };
    if extra.bytes().any(|byte| byte != b'0') {
        return Err("decimal scale does not match the column");
    }
    let mut digits = String::new();
    digits.push_str(whole);
    digits.push_str(kept);
    for _ in kept.len()..scale_len {
        digits.push('0');
    }
    let magnitude: i128 = if digits.bytes().all(|byte| byte == b'0') {
        0
    } else {
        digits.parse().map_err(|_| "decimal does not fit")?
    };
    if negative {
        magnitude.checked_neg().ok_or("decimal does not fit")
    } else {
        Ok(magnitude)
    }
}

fn dec_expr(minor: i128, precision: u8, scale: u8) -> Result<ScalarExpr> {
    let negative = minor < 0;
    let magnitude = i128::try_from(minor.unsigned_abs())
        .map_err(|_| Error::type_error("decimal does not fit"))?;
    let literal = ScalarExpr::Lit(Literal::Dec {
        minor: magnitude,
        precision: scale.max(digit_count(magnitude)),
        scale,
    });
    let cast = ScalarExpr::Cast {
        expr: Box::new(literal),
        ty: TypeRef::dec(precision, scale)?,
    };
    if negative {
        Ok(ScalarExpr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(cast),
        })
    } else {
        Ok(cast)
    }
}

fn digit_count(magnitude: i128) -> u8 {
    let mut n = magnitude.unsigned_abs();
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

fn rel_cell(cell: &str, row: u32, column: &str) -> Result<ScalarExpr> {
    if cell.is_empty() {
        return Err(cell_err(row, column, "expected a Rel literal"));
    }
    let expr = parse_scalar(cell).map_err(|err| cell_err(row, column, &err.message))?;
    if has_param_scalar(&expr) {
        return Err(cell_err(row, column, "a cell cannot contain a parameter"));
    }
    Ok(expr)
}

fn cell_err(row: u32, column: &str, detail: &str) -> Error {
    Error::type_error(format!("row {row}, column `{column}`: {detail}"))
}

fn row_number(index: usize) -> Result<u32> {
    u32::try_from(index + 1).map_err(|_| Error::type_error("CSV has too many rows"))
}

fn field_word(count: usize) -> &'static str {
    if count == 1 { "field" } else { "fields" }
}

fn parse_csv(text: &str) -> Result<Vec<Vec<String>>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.is_empty() {
        return Err(Error::type_error("CSV has no header"));
    }
    let mut scan = Scan {
        text,
        index: 0,
        row: 0,
    };
    let mut records = Vec::new();
    while scan.index < scan.text.len() {
        records.push(scan.record()?);
    }
    if records.is_empty() {
        return Err(Error::type_error("CSV has no header"));
    }
    Ok(records)
}

struct Scan<'a> {
    text: &'a str,
    index: usize,
    row: u32,
}

impl Scan<'_> {
    fn record(&mut self) -> Result<Vec<String>> {
        self.row = self
            .row
            .checked_add(1)
            .ok_or_else(|| Error::type_error("CSV has too many rows"))?;
        let mut fields = Vec::new();
        loop {
            let field = if self.peek() == Some('"') {
                self.quoted()?
            } else {
                self.plain()?
            };
            fields.push(field);
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some('\n') => {
                    self.bump();
                    break;
                }
                Some('\r') => {
                    self.bump();
                    if self.peek() == Some('\n') {
                        self.bump();
                    }
                    break;
                }
                Some(_) => {
                    return Err(Error::type_error(format!(
                        "row {} has text after a quoted field",
                        self.row
                    )));
                }
                None => break,
            }
        }
        Ok(fields)
    }

    fn plain(&mut self) -> Result<String> {
        let mut out = String::new();
        while let Some(ch) = self.peek() {
            match ch {
                ',' | '\n' | '\r' => break,
                '"' => {
                    return Err(Error::type_error(format!(
                        "row {} has a quote in an unquoted field",
                        self.row
                    )));
                }
                _ => {
                    out.push(ch);
                    self.bump();
                }
            }
        }
        Ok(out)
    }

    fn quoted(&mut self) -> Result<String> {
        self.bump();
        let mut out = String::new();
        loop {
            let Some(ch) = self.bump() else {
                return Err(Error::type_error(format!(
                    "row {} has an unclosed quote",
                    self.row
                )));
            };
            if ch != '"' {
                out.push(ch);
                continue;
            }
            if self.peek() == Some('"') {
                self.bump();
                out.push('"');
                continue;
            }
            return Ok(out);
        }
    }

    fn peek(&self) -> Option<char> {
        self.text[self.index..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.index += ch.len_utf8();
        Some(ch)
    }
}

fn has_param_scalar(expr: &ScalarExpr) -> bool {
    match expr {
        ScalarExpr::Attr { .. } | ScalarExpr::Lit(_) => false,
        ScalarExpr::ParamPos(_) | ScalarExpr::ParamNamed(_) => true,
        ScalarExpr::Selector { arg, .. }
        | ScalarExpr::The(arg)
        | ScalarExpr::Unary { expr: arg, .. } => has_param_scalar(arg),
        ScalarExpr::Cast { expr, .. } => has_param_scalar(expr),
        ScalarExpr::Binary { left, right, .. } => has_param_scalar(left) || has_param_scalar(right),
        ScalarExpr::If { cond, then_, else_ } => {
            has_param_bool(cond) || has_param_scalar(then_) || has_param_scalar(else_)
        }
        ScalarExpr::Construct { fields, .. } => {
            fields.iter().any(|(_, expr)| has_param_scalar(expr))
        }
        ScalarExpr::Case { scrutinee, arms } => {
            has_param_scalar(scrutinee)
                || arms.iter().any(|arm| {
                    arm.guard
                        .as_ref()
                        .is_some_and(|guard| has_param_bool(guard))
                        || match &arm.body {
                            crate::ast::CaseBody::Scalar(expr) => has_param_scalar(expr),
                            crate::ast::CaseBody::Bool(expr) => has_param_bool(expr),
                        }
                })
        }
        ScalarExpr::Tuple(fields) => fields.iter().any(|(_, expr)| has_param_scalar(expr)),
        ScalarExpr::Rel(expr) => has_param_rel(expr),
        ScalarExpr::Apply { args, .. } => args.iter().any(has_param_scalar),
    }
}

fn has_param_bool(expr: &crate::ast::BoolExpr) -> bool {
    use crate::ast::BoolExpr;
    match expr {
        BoolExpr::Lit(_) => false,
        BoolExpr::Value(scalar) => has_param_scalar(scalar),
        BoolExpr::Not(inner) => has_param_bool(inner),
        BoolExpr::And(left, right) | BoolExpr::Or(left, right) => {
            has_param_bool(left) || has_param_bool(right)
        }
        BoolExpr::Cmp(left, _, right) | BoolExpr::StartsWith(left, right) => {
            has_param_scalar(left) || has_param_scalar(right)
        }
        BoolExpr::RelCmp(left, _, right) => has_param_rel(left) || has_param_rel(right),
        BoolExpr::Exists(inner) => has_param_rel(inner),
        BoolExpr::Is { scrutinee, .. } => has_param_scalar(scrutinee),
        BoolExpr::Case { scrutinee, arms } => {
            has_param_scalar(scrutinee)
                || arms.iter().any(|arm| {
                    arm.guard
                        .as_ref()
                        .is_some_and(|guard| has_param_bool(guard))
                        || match &arm.body {
                            crate::ast::CaseBody::Scalar(expr) => has_param_scalar(expr),
                            crate::ast::CaseBody::Bool(expr) => has_param_bool(expr),
                        }
                })
        }
    }
}

fn has_param_rel(expr: &RelExpr) -> bool {
    match expr {
        RelExpr::Var(_) | RelExpr::Dee | RelExpr::Dum | RelExpr::Current => false,
        RelExpr::Apply { args, .. } => args.iter().any(has_param_scalar),
        RelExpr::Literal { tuples, .. } => tuples
            .iter()
            .any(|tuple| tuple.fields.iter().any(|(_, expr)| has_param_scalar(expr))),
        RelExpr::Let { value, body, .. } => has_param_rel(value) || has_param_rel(body),
        RelExpr::Project { input, .. }
        | RelExpr::Rename { input, .. }
        | RelExpr::Group { input, .. }
        | RelExpr::Ungroup { input, .. }
        | RelExpr::Wrap { input, .. }
        | RelExpr::Unwrap { input, .. }
        | RelExpr::TClose { input, .. } => has_param_rel(input),
        RelExpr::Restrict { input, pred } => has_param_rel(input) || has_param_bool(pred),
        RelExpr::Join(left, right)
        | RelExpr::Times(left, right)
        | RelExpr::Union(left, right)
        | RelExpr::Minus(left, right)
        | RelExpr::Intersect(left, right)
        | RelExpr::Matching(left, right)
        | RelExpr::NotMatching(left, right) => has_param_rel(left) || has_param_rel(right),
        RelExpr::Extend { input, items } => {
            has_param_rel(input) || items.iter().any(|(_, expr)| has_param_scalar(expr))
        }
        RelExpr::Summarize { input, aggs, .. } => {
            has_param_rel(input)
                || aggs
                    .iter()
                    .any(|agg| agg.arg.as_ref().is_some_and(has_param_scalar))
        }
        RelExpr::Top {
            input, from, to, ..
        } => has_param_rel(input) || has_param_scalar(from) || has_param_scalar(to),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SyncMode;
    use crate::txn::{Database, OpenOptions, Outcome};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rels-csv-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open(path: &Path) -> Database {
        Database::open(
            path,
            OpenOptions {
                create: true,
                sync: SyncMode::Off,
                ..OpenOptions::default()
            },
        )
        .expect("create")
    }

    fn script(db: &mut Database, src: &str) {
        db.execute_script(src)
            .unwrap_or_else(|err| panic!("{src}: {err}"));
    }

    fn relation(db: &mut Database, src: &str) -> RelationValue {
        match db
            .execute_script(src)
            .unwrap_or_else(|err| panic!("{src}: {err}"))
            .as_slice()
        {
            [Outcome::Relation(relation)] => relation.clone(),
            other => panic!("{src}: {other:?}"),
        }
    }

    #[test]
    fn the_parser_keeps_quotes_line_breaks_and_a_trailing_break() {
        let records = parse_csv("id,city\r\n1,\"York, \"\"ME\"\"\"\r\n2,\"a\nb\"\n").expect("csv");
        assert_eq!(
            records,
            vec![
                vec!["id".to_owned(), "city".to_owned()],
                vec!["1".to_owned(), "York, \"ME\"".to_owned()],
                vec!["2".to_owned(), "a\nb".to_owned()],
            ]
        );
        let bom = parse_csv("\u{feff}id, city \n").expect("bom");
        assert_eq!(bom, vec![vec!["id".to_owned(), " city ".to_owned()]]);
        assert!(
            parse_csv("")
                .expect_err("empty")
                .to_string()
                .contains("header")
        );
        assert!(
            parse_csv("id\n\"unterminated")
                .expect_err("quote")
                .to_string()
                .contains("unclosed")
        );
        assert!(
            parse_csv("id\n\"a\" b\n")
                .expect_err("stray")
                .to_string()
                .contains("after a quoted")
        );
    }

    #[test]
    fn flat_values_export_and_import_in_declaration_order() {
        let tmp = TempDir::new();
        let mut db = open(&tmp.0.join("flat.rels"));
        script(
            &mut db,
            r#"
            RELATION R {
              id INT,
              city TEXT,
              ok BOOL,
              raw BYTES,
              price DEC(8, 2)
            } { KEY { id } };
            INSERT R RELATION {
              id INT, city TEXT, ok BOOL, raw BYTES, price DEC(8, 2)
            } {
              TUPLE { id 1, city "York, ME", ok TRUE, raw X'DEAD', price CAST(1.50 AS DEC(8, 2)) },
              TUPLE {
                id 2,
                city "say \"hi\"\n",
                ok FALSE,
                raw X'',
                price CAST(0.00 AS DEC(8, 2))
              }
            };
            "#,
        );
        let stored = relation(&mut db, "R;");
        let csv = db.format_csv(&stored).expect("csv");
        assert_eq!(
            csv,
            "id,city,ok,raw,price\n1,\"York, ME\",TRUE,DEAD,1.50\n2,\"say \"\"hi\"\"\n\",FALSE,,0.00"
        );
        script(&mut db, "DELETE R;");
        assert_eq!(db.import_csv("R", &format!("{csv}\n")).expect("import"), 2);
        assert_eq!(relation(&mut db, "R;"), stored);

        let err = db
            .import_csv("R", "id,city,ok,raw,price\n1,London,true,AA,1.500\n")
            .expect_err("key");
        assert!(matches!(err.kind, ErrorKind::Constraint { .. }), "{err}");
        assert_eq!(relation(&mut db, "R;"), stored);

        script(&mut db, "DELETE R;");
        assert_eq!(
            db.import_csv("R", "price,id,city,ok,raw\n1.500,9,東京,true,x'dead'\n")
                .expect("reorder"),
            1
        );
        let got = relation(&mut db, "R;");
        let again = db.format_csv(&got).expect("again");
        assert_eq!(again, "id,city,ok,raw,price\n9,東京,TRUE,DEAD,1.50");
        assert!(
            db.import_csv("R", "id,city,ok,raw,price\n3,x,TRUE,AA,1.501\n")
                .expect_err("scale")
                .to_string()
                .contains("scale")
        );
        assert_eq!(relation(&mut db, "R;").len(), 1);
    }

    #[test]
    fn nested_values_round_trip_and_a_bad_file_inserts_nothing() {
        let tmp = TempDir::new();
        let mut db = open(&tmp.0.join("nested.rels"));
        script(
            &mut db,
            r#"
            TYPE Sno POSSREP { TEXT };
            RELATION N {
              id INT,
              sno Sno,
              mark Option<INT>,
              spot TUPLE { x INT, y INT }
            } { KEY { id } };
            INSERT N RELATION {
              TUPLE {
                id 1,
                sno Sno("S1"),
                mark Option<Int>::Some { value 10 },
                spot TUPLE { x 1, y 2 }
              },
              TUPLE {
                id 2,
                sno Sno("S2"),
                mark Option<Int>::None,
                spot TUPLE { x 0, y 0 }
              }
            };
            VIEW V AS N { id };
            "#,
        );
        let stored = relation(&mut db, "N;");
        let csv = db.format_csv(&stored).expect("csv");
        assert!(csv.contains("Sno(\"\"S1\"\")"), "{csv}");
        assert!(csv.contains("Option<Int>::None"), "{csv}");
        assert!(csv.starts_with("id,sno,mark,spot\n"), "{csv}");
        script(&mut db, "DELETE N;");
        db.import_csv("N", &csv).expect("import");
        assert_eq!(relation(&mut db, "N;"), stored);

        assert_eq!(db.import_csv("N", "id,sno,mark,spot\n").expect("header"), 0);
        let err = db
            .import_csv("N", "id\n-9223372036854775808\n")
            .expect_err("missing");
        assert!(err.to_string().contains("missing column"), "{err}");
        assert!(
            db.import_csv("V", &csv)
                .expect_err("view")
                .to_string()
                .contains("cannot assign")
        );
        assert!(
            db.import_csv("Missing", "id\n1\n")
                .expect_err("missing relation")
                .to_string()
                .contains("unknown relation")
        );
        assert!(
            db.import_csv("N", "id,id,sno,mark,spot\n")
                .expect_err("duplicate")
                .to_string()
                .contains("duplicate column")
        );
        assert!(
            db.import_csv(
                "N",
                "id,sno,mark,spot\n3,Sno($1),Option<Int>::None,\"TUPLE { x 0, y 0 }\"\n"
            )
            .expect_err("param")
            .to_string()
            .contains("parameter")
        );
        assert_eq!(relation(&mut db, "N;"), stored);

        let dee = relation(&mut db, "TABLE_DEE;");
        let err = db.format_csv(&dee).expect_err("dee");
        assert!(matches!(err.kind, ErrorKind::Type), "{err}");
        assert!(err.to_string().contains("needs an attribute"), "{err}");

        script(&mut db, "RELATION W { id INT } { KEY { id } };");
        assert_eq!(
            db.import_csv("W", "id\n-9223372036854775808\n")
                .expect("min"),
            1
        );
        let min = relation(&mut db, "W;");
        assert_eq!(
            db.format_csv(&min).expect("min csv"),
            "id\n-9223372036854775808"
        );
    }

    #[test]
    fn an_open_transaction_keeps_an_import_until_rollback() {
        let tmp = TempDir::new();
        let mut db = open(&tmp.0.join("txn.rels"));
        let mut txn = db.begin().expect("begin");
        txn.execute_script("RELATION R { id INT } { KEY { id } };")
            .expect("ddl");
        assert_eq!(txn.import_csv("R", "id\n4\n").expect("import"), 1);
        let err = txn
            .import_csv("R", "id\n5\n4\n")
            .expect_err("duplicate in the file");
        assert!(matches!(err.kind, ErrorKind::Constraint { .. }), "{err}");
        match txn.execute_script("R;").expect("read").as_slice() {
            [Outcome::Relation(relation)] => assert_eq!(relation.len(), 1),
            other => panic!("read, got {other:?}"),
        }
        txn.rollback().expect("rollback");
        let err = db.execute_script("R;").expect_err("rolled back");
        assert!(err.to_string().contains("unknown relation"), "{err}");
    }

    #[test]
    fn a_scalar_cell_prints_as_the_canonical_literal() {
        let expr = parse_scalar(r#"Sno("S1")"#).expect("scalar");
        assert_eq!(crate::ast::print::scalar_to_string(&expr), r#"Sno("S1")"#);
        assert!(!has_param_scalar(&expr));
        assert!(has_param_scalar(&parse_scalar("$1").expect("param")));
    }
}
