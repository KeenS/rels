//! Version-1 bound blob.
//!
//! The first byte is the version. Attribute names and relation names are not stored:
//! a relation is a [`RelId`](super::RelId) and an attribute is an ordinal. Decoded
//! headings are named `v0`, `v1`, … from those ordinals. Literal text is stored.
//! A non-builtin [`TypeRef`](crate::value::TypeRef) is stored by its name because
//! `DEC(p, s)` and a possrep have no catalog type id on the cast node.
//!
//! The predicate tags cover comparison, `AND` / `OR` / `NOT`, uncorrelated `EXISTS`,
//! relation comparison, `STARTS_WITH`, `CASE`, and `IS`. A database constraint uses this blob.

#![cfg_attr(not(test), allow(dead_code))]

use crate::ast::{AggFunc, BinOp, CmpOp, RelCmpOp, UnaryOp};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::value::{Heading, Ident, RelationValue, Tuple, TypeRef, Value};

use super::{
    AttrRef, Bound, BoundAgg, BoundBool, BoundCaseArm, BoundCaseBody, BoundFieldPat, BoundKind,
    BoundPattern, BoundScalar, Op, OpKind, RelId,
};

const VERSION: u8 = 1;
const MAX_DEPTH: u32 = 256;
const TOP_OP: u8 = 1;
const TOP_PRED: u8 = 2;

/// Encode an [`Op`](super::Op). The version byte is 1.
pub(crate) fn encode_op(op: &Op) -> Result<Vec<u8>> {
    let mut w = W::default();
    w.u8(VERSION);
    w.u8(TOP_OP);
    w.op(op, 0)?;
    Ok(w.bytes)
}

/// Encode a predicate, including a type constraint.
pub(crate) fn encode_pred(pred: &BoundBool) -> Result<Vec<u8>> {
    let mut w = W::default();
    w.u8(VERSION);
    w.u8(TOP_PRED);
    w.boolean(pred, 0)?;
    Ok(w.bytes)
}

/// Decode an [`Op`](super::Op). A version other than 1 is [`ErrorKind::UnsupportedVersion`].
pub(crate) fn decode_op(bytes: &[u8]) -> Result<Op> {
    let mut r = R { rest: bytes };
    let version = r.u8()?;
    if version != VERSION {
        return Err(unsupported_version(version));
    }
    if r.u8()? != TOP_OP {
        return Err(corrupt("bound blob is not an operator"));
    }
    let op = r.op(0)?;
    if !r.rest.is_empty() {
        return Err(corrupt("trailing bytes in a bound blob"));
    }
    Ok(op)
}

/// Decode a predicate. A version other than 1 is [`ErrorKind::UnsupportedVersion`].
pub(crate) fn decode_pred(bytes: &[u8]) -> Result<BoundBool> {
    let mut r = R { rest: bytes };
    let version = r.u8()?;
    if version != VERSION {
        return Err(unsupported_version(version));
    }
    if r.u8()? != TOP_PRED {
        return Err(corrupt("bound blob is not a predicate"));
    }
    let pred = r.boolean(0)?;
    if !r.rest.is_empty() {
        return Err(corrupt("trailing bytes in a bound blob"));
    }
    Ok(pred)
}

#[derive(Default)]
struct W {
    bytes: Vec<u8>,
}

struct R<'a> {
    rest: &'a [u8],
}

fn deepen(depth: u32) -> Result<u32> {
    match depth.checked_add(1) {
        Some(next) if next <= MAX_DEPTH => Ok(next),
        _ => Err(Error::new(
            ErrorKind::Limits(LimitKind::Depth),
            "bound blob is nested too deeply",
        )),
    }
}

fn corrupt(message: &str) -> Error {
    Error::new(ErrorKind::Corruption { page_id: None }, message)
}

fn unsupported_version(found: u8) -> Error {
    Error::new(
        ErrorKind::UnsupportedVersion {
            found: u32::from(found),
        },
        format!("bound blob version {found} is not supported"),
    )
}

fn len_u32(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| {
        Error::new(
            ErrorKind::Limits(LimitKind::Memory),
            "bound blob length does not fit",
        )
    })
}

impl W {
    fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.bytes.extend(value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.bytes.extend(value.to_le_bytes());
    }

    fn i64(&mut self, value: i64) {
        self.bytes.extend(value.to_le_bytes());
    }

    fn i128(&mut self, value: i128) {
        self.bytes.extend(value.to_le_bytes());
    }

    fn bytes(&mut self, value: &[u8]) -> Result<()> {
        self.u32(len_u32(value.len())?);
        self.bytes.extend(value);
        Ok(())
    }

    fn text(&mut self, value: &str) -> Result<()> {
        self.bytes(value.as_bytes())
    }

    fn op(&mut self, op: &Op, depth: u32) -> Result<()> {
        let depth = deepen(depth)?;
        self.keys(&op.keys)?;
        self.heading(&op.heading, depth)?;
        self.op_kind(&op.kind, depth)
    }

    fn bound(&mut self, bound: &Bound, depth: u32) -> Result<()> {
        let depth = deepen(depth)?;
        self.keys(&bound.keys)?;
        self.heading(&bound.heading, depth)?;
        self.bound_kind(&bound.kind, depth)
    }

    fn keys(&mut self, keys: &Option<Vec<Vec<u16>>>) -> Result<()> {
        match keys {
            None => self.u8(0),
            Some(keys) => {
                self.u8(1);
                self.u32(len_u32(keys.len())?);
                for key in keys {
                    self.u32(len_u32(key.len())?);
                    for ord in key {
                        self.u16(*ord);
                    }
                }
            }
        }
        Ok(())
    }

    fn heading(&mut self, heading: &Heading, depth: u32) -> Result<()> {
        let depth = deepen(depth)?;
        self.u32(len_u32(heading.len())?);
        for attr in heading.attrs() {
            self.u16(attr.ordinal);
            self.ty(&attr.ty, depth)?;
        }
        Ok(())
    }

    fn ty(&mut self, ty: &TypeRef, depth: u32) -> Result<()> {
        let depth = deepen(depth)?;
        match ty {
            TypeRef::Named { name, args } if args.is_empty() && is_builtin(name.as_str()) => {
                self.u8(builtin_tag(name.as_str()));
            }
            TypeRef::Dec { precision, scale } => {
                self.u8(5);
                self.u8(*precision);
                self.u8(*scale);
            }
            TypeRef::Relation(heading) => {
                self.u8(6);
                self.heading(heading, depth)?;
            }
            TypeRef::Tuple(heading) => {
                self.u8(7);
                self.heading(heading, depth)?;
            }
            TypeRef::Named { name, args } => {
                self.u8(8);
                self.text(name.as_str())?;
                self.u32(len_u32(args.len())?);
                for arg in args {
                    self.ty(arg, depth)?;
                }
            }
        }
        Ok(())
    }

    fn op_kind(&mut self, kind: &OpKind, depth: u32) -> Result<()> {
        match kind {
            OpKind::Get { rel } => {
                self.u8(1);
                self.u32(rel.0);
            }
            OpKind::Literal { rows } => {
                self.u8(2);
                self.rows(rows, depth)?;
            }
            OpKind::Dee => self.u8(3),
            OpKind::Dum => self.u8(4),
            OpKind::Let { value, body } => {
                self.u8(5);
                self.op(value, depth)?;
                self.op(body, depth)?;
            }
            OpKind::WithRef { slot } => {
                self.u8(6);
                self.u16(*slot);
            }
            OpKind::Project { input, keep } => {
                self.u8(7);
                self.op(input, depth)?;
                self.ords(keep)?;
            }
            OpKind::Restrict { input, pred } => {
                self.u8(8);
                self.op(input, depth)?;
                self.boolean(pred, depth)?;
            }
            OpKind::Rename { input } => {
                self.u8(9);
                self.op(input, depth)?;
            }
            OpKind::Join { left, right, on } => {
                self.u8(10);
                self.op(left, depth)?;
                self.op(right, depth)?;
                self.pairs(on)?;
            }
            OpKind::Times { left, right } => {
                self.u8(11);
                self.op(left, depth)?;
                self.op(right, depth)?;
            }
            OpKind::Union(left, right) => {
                self.u8(12);
                self.op(left, depth)?;
                self.op(right, depth)?;
            }
            OpKind::Minus(left, right) => {
                self.u8(13);
                self.op(left, depth)?;
                self.op(right, depth)?;
            }
            OpKind::Intersect(left, right) => {
                self.u8(14);
                self.op(left, depth)?;
                self.op(right, depth)?;
            }
            OpKind::Matching { left, right, on } => {
                self.u8(15);
                self.op(left, depth)?;
                self.op(right, depth)?;
                self.pairs(on)?;
            }
            OpKind::NotMatching { left, right, on } => {
                self.u8(16);
                self.op(left, depth)?;
                self.op(right, depth)?;
                self.pairs(on)?;
            }
            OpKind::Extend { input, items } => {
                self.u8(17);
                self.op(input, depth)?;
                self.scalars(items, depth)?;
            }
            OpKind::TClose { input, from, to } => {
                self.u8(31);
                self.op(input, depth)?;
                self.u16(*from);
                self.u16(*to);
            }
            OpKind::Summarize { input, group, aggs } => {
                self.u8(18);
                self.op(input, depth)?;
                self.ords(group)?;
                self.aggs(aggs, depth)?;
            }
            OpKind::Group { input, cols } => {
                self.u8(19);
                self.op(input, depth)?;
                self.ords(cols)?;
            }
            OpKind::Ungroup { input, attr } => {
                self.u8(20);
                self.op(input, depth)?;
                self.u16(*attr);
            }
            OpKind::Wrap { input, cols } => {
                self.u8(21);
                self.op(input, depth)?;
                self.ords(cols)?;
            }
            OpKind::Unwrap { input, attr } => {
                self.u8(22);
                self.op(input, depth)?;
                self.u16(*attr);
            }
            OpKind::Top {
                input,
                from,
                to,
                by,
                ord,
            } => {
                self.u8(30);
                self.op(input, depth)?;
                self.scalar(from, depth)?;
                self.scalar(to, depth)?;
                self.ords(by)?;
                match ord {
                    None => self.u8(0),
                    Some(ord) => {
                        self.u8(1);
                        self.u16(*ord);
                    }
                }
            }
            OpKind::DeltaInsert { rel, input } => {
                self.u8(23);
                self.u32(rel.0);
                self.op(input, depth)?;
            }
            OpKind::DeltaUnion { rel, input } => {
                self.u8(24);
                self.u32(rel.0);
                self.op(input, depth)?;
            }
            OpKind::DeltaMinus { rel, input } => {
                self.u8(25);
                self.u32(rel.0);
                self.op(input, depth)?;
            }
            OpKind::DeltaDelete { rel, pred } => {
                self.u8(26);
                self.u32(rel.0);
                self.boolean(pred, depth)?;
            }
            OpKind::DeltaUpdate { rel, pred, sets } => {
                self.u8(27);
                self.u32(rel.0);
                self.boolean(pred, depth)?;
                self.sets(sets, depth)?;
            }
            OpKind::Replace { rel, input } => {
                self.u8(28);
                self.u32(rel.0);
                self.op(input, depth)?;
            }
            OpKind::MultiWrite { arms } => {
                self.u8(29);
                self.u32(len_u32(arms.len())?);
                for arm in arms {
                    self.op(arm, depth)?;
                }
            }
        }
        Ok(())
    }

    fn bound_kind(&mut self, kind: &BoundKind, depth: u32) -> Result<()> {
        match kind {
            BoundKind::Get { rel } => {
                self.u8(1);
                self.u32(rel.0);
            }
            BoundKind::Literal { rows } => {
                self.u8(2);
                self.rows(rows, depth)?;
            }
            BoundKind::Dee => self.u8(3),
            BoundKind::Dum => self.u8(4),
            BoundKind::Let { value, body } => {
                self.u8(5);
                self.bound(value, depth)?;
                self.bound(body, depth)?;
            }
            BoundKind::WithRef { slot } => {
                self.u8(6);
                self.u16(*slot);
            }
            BoundKind::Project { input, keep } => {
                self.u8(7);
                self.bound(input, depth)?;
                self.ords(keep)?;
            }
            BoundKind::Restrict { input, pred } => {
                self.u8(8);
                self.bound(input, depth)?;
                self.boolean(pred, depth)?;
            }
            BoundKind::Rename { input } => {
                self.u8(9);
                self.bound(input, depth)?;
            }
            BoundKind::Join { left, right, on } => {
                self.u8(10);
                self.bound(left, depth)?;
                self.bound(right, depth)?;
                self.pairs(on)?;
            }
            BoundKind::Times { left, right } => {
                self.u8(11);
                self.bound(left, depth)?;
                self.bound(right, depth)?;
            }
            BoundKind::Union(left, right) => {
                self.u8(12);
                self.bound(left, depth)?;
                self.bound(right, depth)?;
            }
            BoundKind::Minus(left, right) => {
                self.u8(13);
                self.bound(left, depth)?;
                self.bound(right, depth)?;
            }
            BoundKind::Intersect(left, right) => {
                self.u8(14);
                self.bound(left, depth)?;
                self.bound(right, depth)?;
            }
            BoundKind::Matching { left, right, on } => {
                self.u8(15);
                self.bound(left, depth)?;
                self.bound(right, depth)?;
                self.pairs(on)?;
            }
            BoundKind::NotMatching { left, right, on } => {
                self.u8(16);
                self.bound(left, depth)?;
                self.bound(right, depth)?;
                self.pairs(on)?;
            }
            BoundKind::Extend { input, items } => {
                self.u8(17);
                self.bound(input, depth)?;
                self.scalars(items, depth)?;
            }
            BoundKind::TClose { input, from, to } => {
                self.u8(31);
                self.bound(input, depth)?;
                self.u16(*from);
                self.u16(*to);
            }
            BoundKind::Summarize { input, group, aggs } => {
                self.u8(18);
                self.bound(input, depth)?;
                self.ords(group)?;
                self.aggs(aggs, depth)?;
            }
            BoundKind::Group { input, cols } => {
                self.u8(19);
                self.bound(input, depth)?;
                self.ords(cols)?;
            }
            BoundKind::Ungroup { input, attr } => {
                self.u8(20);
                self.bound(input, depth)?;
                self.u16(*attr);
            }
            BoundKind::Wrap { input, cols } => {
                self.u8(21);
                self.bound(input, depth)?;
                self.ords(cols)?;
            }
            BoundKind::Unwrap { input, attr } => {
                self.u8(22);
                self.bound(input, depth)?;
                self.u16(*attr);
            }
            BoundKind::Image => self.u8(29),
            BoundKind::Top {
                input,
                from,
                to,
                by,
                ord,
            } => {
                self.u8(28);
                self.bound(input, depth)?;
                self.scalar(from, depth)?;
                self.scalar(to, depth)?;
                self.ords(by)?;
                match ord {
                    None => self.u8(0),
                    Some(ord) => {
                        self.u8(1);
                        self.u16(*ord);
                    }
                }
            }
            BoundKind::Insert { rel, input } => {
                self.u8(23);
                self.u32(rel.0);
                self.bound(input, depth)?;
            }
            BoundKind::Delete { rel, pred } => {
                self.u8(24);
                self.u32(rel.0);
                self.boolean(pred, depth)?;
            }
            BoundKind::Update { rel, pred, sets } => {
                self.u8(25);
                self.u32(rel.0);
                self.boolean(pred, depth)?;
                self.sets(sets, depth)?;
            }
            BoundKind::Assign { rel, input } => {
                self.u8(26);
                self.u32(rel.0);
                self.bound(input, depth)?;
            }
            BoundKind::Writes { arms } => {
                self.u8(27);
                self.u32(len_u32(arms.len())?);
                for arm in arms {
                    self.bound(arm, depth)?;
                }
            }
        }
        Ok(())
    }

    fn boolean(&mut self, pred: &BoundBool, depth: u32) -> Result<()> {
        let depth = deepen(depth)?;
        match pred {
            BoundBool::Lit(value) => {
                self.u8(1);
                self.u8(u8::from(*value));
            }
            BoundBool::Not(inner) => {
                self.u8(2);
                self.boolean(inner, depth)?;
            }
            BoundBool::And(left, right) => {
                self.u8(3);
                self.boolean(left, depth)?;
                self.boolean(right, depth)?;
            }
            BoundBool::Or(left, right) => {
                self.u8(4);
                self.boolean(left, depth)?;
                self.boolean(right, depth)?;
            }
            BoundBool::Cmp(left, op, right) => {
                self.u8(5);
                self.scalar(left, depth)?;
                self.u8(cmp_tag(*op));
                self.scalar(right, depth)?;
            }
            BoundBool::RelCmp(left, op, right) => {
                self.u8(6);
                self.bound(left, depth)?;
                self.u8(rel_cmp_tag(*op));
                self.bound(right, depth)?;
            }
            BoundBool::Exists(inner) => {
                self.u8(7);
                self.bound(inner, depth)?;
            }
            BoundBool::StartsWith(left, right) => {
                self.u8(10);
                self.scalar(left, depth)?;
                self.scalar(right, depth)?;
            }
            BoundBool::Is {
                scrutinee,
                type_id,
                variant_ord,
            } => {
                self.u8(8);
                self.scalar(scrutinee, depth)?;
                self.u32(*type_id);
                self.u32(*variant_ord);
            }
            BoundBool::Case { scrutinee, arms } => {
                self.u8(9);
                self.scalar(scrutinee, depth)?;
                self.arms(arms, depth)?;
            }
        }
        Ok(())
    }

    fn scalar(&mut self, scalar: &BoundScalar, depth: u32) -> Result<()> {
        let depth = deepen(depth)?;
        match scalar {
            BoundScalar::Attr(attr) => {
                self.u8(1);
                self.u16(attr.input);
                self.u16(attr.ordinal);
            }
            BoundScalar::Lit(value) => {
                self.u8(2);
                self.value(value, depth)?;
            }
            BoundScalar::Param(index) => {
                self.u8(3);
                self.u32(*index);
            }
            BoundScalar::Selector { type_id, arg } => {
                self.u8(4);
                self.u32(*type_id);
                self.scalar(arg, depth)?;
            }
            BoundScalar::The(arg) => {
                self.u8(5);
                self.scalar(arg, depth)?;
            }
            BoundScalar::Cast { ty, arg } => {
                self.u8(6);
                self.ty(ty, depth)?;
                self.scalar(arg, depth)?;
            }
            BoundScalar::Unary(op, arg) => {
                self.u8(7);
                self.u8(unary_tag(*op));
                self.scalar(arg, depth)?;
            }
            BoundScalar::Binary(op, left, right) => {
                self.u8(8);
                self.u8(bin_tag(*op));
                self.scalar(left, depth)?;
                self.scalar(right, depth)?;
            }
            BoundScalar::If(cond, then_, else_) => {
                self.u8(9);
                self.boolean(cond, depth)?;
                self.scalar(then_, depth)?;
                self.scalar(else_, depth)?;
            }
            BoundScalar::Construct {
                type_id,
                variant_ord,
                fields,
            } => {
                self.u8(10);
                self.u32(*type_id);
                self.u32(*variant_ord);
                self.scalars(fields, depth)?;
            }
            BoundScalar::Case { scrutinee, arms } => {
                self.u8(11);
                self.scalar(scrutinee, depth)?;
                self.arms(arms, depth)?;
            }
            BoundScalar::Tuple { heading, fields } => {
                self.u8(12);
                if fields.len() != heading.len() {
                    return Err(corrupt("tuple field"));
                }
                self.u32(len_u32(fields.len())?);
                for (attr, field) in heading.attrs().iter().zip(fields) {
                    self.text(attr.name.as_str())?;
                    self.ty(&attr.ty, depth)?;
                    self.scalar(field, depth)?;
                }
            }
            BoundScalar::Rel(inner) => {
                self.u8(13);
                self.bound(inner, depth)?;
            }
        }
        Ok(())
    }

    fn value(&mut self, value: &Value, depth: u32) -> Result<()> {
        let depth = deepen(depth)?;
        match value {
            Value::Bool(value) => {
                self.u8(1);
                self.u8(u8::from(*value));
            }
            Value::Int(value) => {
                self.u8(2);
                self.i64(*value);
            }
            Value::Text(value) => {
                self.u8(3);
                self.text(value)?;
            }
            Value::Bytes(value) => {
                self.u8(4);
                self.bytes(value)?;
            }
            Value::Dec {
                minor,
                precision,
                scale,
            } => {
                self.u8(5);
                self.i128(*minor);
                self.u8(*precision);
                self.u8(*scale);
            }
            Value::Tuple(tuple) => {
                self.u8(6);
                self.u32(len_u32(tuple.len())?);
                for value in tuple.values() {
                    self.value(value, depth)?;
                }
            }
            Value::Relation(relation) => {
                self.u8(7);
                self.heading(relation.heading(), depth)?;
                self.u32(len_u32(relation.len())?);
                for tuple in relation.iter() {
                    self.u32(len_u32(tuple.len())?);
                    for value in tuple.values() {
                        self.value(value, depth)?;
                    }
                }
            }
            Value::Nominal { type_id, rep } => {
                self.u8(8);
                self.u32(*type_id);
                self.value(rep, depth)?;
            }
            Value::Sum {
                type_id,
                variant_ord,
                fields,
            } => {
                self.u8(9);
                self.u32(*type_id);
                self.u32(*variant_ord);
                self.u32(len_u32(fields.len())?);
                for value in fields.iter() {
                    self.value(value, depth)?;
                }
            }
        }
        Ok(())
    }

    fn rows(&mut self, rows: &[Vec<BoundScalar>], depth: u32) -> Result<()> {
        self.u32(len_u32(rows.len())?);
        for row in rows {
            self.scalars(row, depth)?;
        }
        Ok(())
    }

    fn scalars(&mut self, scalars: &[BoundScalar], depth: u32) -> Result<()> {
        self.u32(len_u32(scalars.len())?);
        for scalar in scalars {
            self.scalar(scalar, depth)?;
        }
        Ok(())
    }

    fn ords(&mut self, ords: &[u16]) -> Result<()> {
        self.u32(len_u32(ords.len())?);
        for ord in ords {
            self.u16(*ord);
        }
        Ok(())
    }

    fn pairs(&mut self, pairs: &[(u16, u16)]) -> Result<()> {
        self.u32(len_u32(pairs.len())?);
        for (left, right) in pairs {
            self.u16(*left);
            self.u16(*right);
        }
        Ok(())
    }

    fn sets(&mut self, sets: &[(u16, BoundScalar)], depth: u32) -> Result<()> {
        self.u32(len_u32(sets.len())?);
        for (ord, scalar) in sets {
            self.u16(*ord);
            self.scalar(scalar, depth)?;
        }
        Ok(())
    }

    fn aggs(&mut self, aggs: &[BoundAgg], depth: u32) -> Result<()> {
        self.u32(len_u32(aggs.len())?);
        for agg in aggs {
            self.u8(agg_tag(agg.func));
            match &agg.arg {
                None => self.u8(0),
                Some(arg) => {
                    self.u8(1);
                    self.scalar(arg, depth)?;
                }
            }
        }
        Ok(())
    }

    fn arms(&mut self, arms: &[BoundCaseArm], depth: u32) -> Result<()> {
        self.u32(len_u32(arms.len())?);
        for arm in arms {
            self.pattern(&arm.pattern, depth)?;
            match &arm.guard {
                None => self.u8(0),
                Some(guard) => {
                    self.u8(1);
                    self.boolean(guard, depth)?;
                }
            }
            match &arm.body {
                BoundCaseBody::Scalar(scalar) => {
                    self.u8(1);
                    self.scalar(scalar, depth)?;
                }
                BoundCaseBody::Bool(pred) => {
                    self.u8(2);
                    self.boolean(pred, depth)?;
                }
            }
        }
        Ok(())
    }

    fn pattern(&mut self, pattern: &BoundPattern, depth: u32) -> Result<()> {
        let depth = deepen(depth)?;
        match pattern {
            BoundPattern::Wild => self.u8(1),
            BoundPattern::Bind(slot) => {
                self.u8(2);
                self.u16(*slot);
            }
            BoundPattern::Variant {
                variant_ord,
                fields,
            } => {
                self.u8(3);
                self.u32(*variant_ord);
                self.fields(fields, depth)?;
            }
            BoundPattern::Tuple(fields) => {
                self.u8(4);
                self.fields(fields, depth)?;
            }
        }
        Ok(())
    }

    fn fields(&mut self, fields: &[BoundFieldPat], depth: u32) -> Result<()> {
        self.u32(len_u32(fields.len())?);
        for field in fields {
            self.u16(field.ordinal);
            self.pattern(&field.pat, depth)?;
        }
        Ok(())
    }
}

impl R<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        if self.rest.len() < n {
            return Err(corrupt("truncated bound blob"));
        }
        let (head, tail) = self.rest.split_at(n);
        self.rest = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn i64(&mut self) -> Result<i64> {
        let bytes = self.take(8)?;
        let mut wide = [0; 8];
        wide.copy_from_slice(bytes);
        Ok(i64::from_le_bytes(wide))
    }

    fn i128(&mut self) -> Result<i128> {
        let bytes = self.take(16)?;
        let mut wide = [0; 16];
        wide.copy_from_slice(bytes);
        Ok(i128::from_le_bytes(wide))
    }

    fn count(&mut self) -> Result<usize> {
        let n = usize::try_from(self.u32()?).map_err(|_| corrupt("count"))?;
        if n > self.rest.len() {
            return Err(corrupt("count exceeds the blob"));
        }
        Ok(n)
    }

    fn text(&mut self) -> Result<String> {
        let n = self.count()?;
        let bytes = self.take(n)?.to_vec();
        String::from_utf8(bytes).map_err(|_| corrupt("text is not utf-8"))
    }

    fn raw(&mut self) -> Result<Vec<u8>> {
        let n = self.count()?;
        Ok(self.take(n)?.to_vec())
    }

    fn flag(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(corrupt("flag is not 0 or 1")),
        }
    }

    fn optional_ord(&mut self) -> Result<Option<u16>> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u16()?)),
            _ => Err(corrupt("flag is not 0 or 1")),
        }
    }

    fn op(&mut self, depth: u32) -> Result<Op> {
        let depth = deepen(depth)?;
        let keys = self.keys()?;
        let heading = self.heading(depth)?;
        let kind = self.op_kind(depth)?;
        Ok(Op {
            heading,
            keys,
            kind,
        })
    }

    fn bound(&mut self, depth: u32) -> Result<Bound> {
        let depth = deepen(depth)?;
        let keys = self.keys()?;
        let heading = self.heading(depth)?;
        let kind = self.bound_kind(depth)?;
        Ok(Bound {
            heading,
            keys,
            kind,
        })
    }

    fn keys(&mut self) -> Result<Option<Vec<Vec<u16>>>> {
        if !self.flag()? {
            return Ok(None);
        }
        let n = self.count()?;
        let mut keys = Vec::with_capacity(n);
        for _ in 0..n {
            let width = self.count()?;
            let mut key = Vec::with_capacity(width);
            for _ in 0..width {
                key.push(self.u16()?);
            }
            keys.push(key);
        }
        Ok(Some(keys))
    }

    fn heading(&mut self, depth: u32) -> Result<Heading> {
        let depth = deepen(depth)?;
        let n = self.count()?;
        let mut attrs = Vec::with_capacity(n);
        for index in 0..n {
            let ordinal = self.u16()?;
            let Some(index) = u16::try_from(index).ok() else {
                return Err(corrupt("heading ordinal"));
            };
            if ordinal != index {
                return Err(corrupt("heading ordinal is not the slot"));
            }
            let ty = self.ty(depth)?;
            attrs.push((synthetic(index)?, ty));
        }
        Heading::try_new(attrs)
    }

    fn ty(&mut self, depth: u32) -> Result<TypeRef> {
        let depth = deepen(depth)?;
        match self.u8()? {
            1 => Ok(builtin_ty("Bool")),
            2 => Ok(builtin_ty("Int")),
            3 => Ok(builtin_ty("Text")),
            4 => Ok(builtin_ty("Bytes")),
            5 => Ok(TypeRef::dec(self.u8()?, self.u8()?)?),
            6 => Ok(TypeRef::Relation(self.heading(depth)?)),
            7 => Ok(TypeRef::Tuple(self.heading(depth)?)),
            8 => {
                let name = Ident::new(self.text()?).map_err(|_| corrupt("type name"))?;
                let n = self.count()?;
                let mut args = Vec::with_capacity(n);
                for _ in 0..n {
                    args.push(self.ty(depth)?);
                }
                Ok(TypeRef::app(name, args))
            }
            _ => Err(corrupt("type tag")),
        }
    }

    fn op_kind(&mut self, depth: u32) -> Result<OpKind> {
        match self.u8()? {
            1 => Ok(OpKind::Get {
                rel: RelId(self.u32()?),
            }),
            2 => Ok(OpKind::Literal {
                rows: self.rows(depth)?,
            }),
            3 => Ok(OpKind::Dee),
            4 => Ok(OpKind::Dum),
            5 => Ok(OpKind::Let {
                value: Box::new(self.op(depth)?),
                body: Box::new(self.op(depth)?),
            }),
            6 => Ok(OpKind::WithRef { slot: self.u16()? }),
            7 => Ok(OpKind::Project {
                input: Box::new(self.op(depth)?),
                keep: self.ords()?,
            }),
            8 => Ok(OpKind::Restrict {
                input: Box::new(self.op(depth)?),
                pred: self.boolean(depth)?,
            }),
            9 => Ok(OpKind::Rename {
                input: Box::new(self.op(depth)?),
            }),
            10 => Ok(OpKind::Join {
                left: Box::new(self.op(depth)?),
                right: Box::new(self.op(depth)?),
                on: self.pairs()?,
            }),
            11 => Ok(OpKind::Times {
                left: Box::new(self.op(depth)?),
                right: Box::new(self.op(depth)?),
            }),
            12 => Ok(OpKind::Union(
                Box::new(self.op(depth)?),
                Box::new(self.op(depth)?),
            )),
            13 => Ok(OpKind::Minus(
                Box::new(self.op(depth)?),
                Box::new(self.op(depth)?),
            )),
            14 => Ok(OpKind::Intersect(
                Box::new(self.op(depth)?),
                Box::new(self.op(depth)?),
            )),
            15 => Ok(OpKind::Matching {
                left: Box::new(self.op(depth)?),
                right: Box::new(self.op(depth)?),
                on: self.pairs()?,
            }),
            16 => Ok(OpKind::NotMatching {
                left: Box::new(self.op(depth)?),
                right: Box::new(self.op(depth)?),
                on: self.pairs()?,
            }),
            17 => Ok(OpKind::Extend {
                input: Box::new(self.op(depth)?),
                items: self.scalars(depth)?,
            }),
            31 => Ok(OpKind::TClose {
                input: Box::new(self.op(depth)?),
                from: self.u16()?,
                to: self.u16()?,
            }),
            18 => Ok(OpKind::Summarize {
                input: Box::new(self.op(depth)?),
                group: self.ords()?,
                aggs: self.aggs(depth)?,
            }),
            19 => Ok(OpKind::Group {
                input: Box::new(self.op(depth)?),
                cols: self.ords()?,
            }),
            20 => Ok(OpKind::Ungroup {
                input: Box::new(self.op(depth)?),
                attr: self.u16()?,
            }),
            21 => Ok(OpKind::Wrap {
                input: Box::new(self.op(depth)?),
                cols: self.ords()?,
            }),
            22 => Ok(OpKind::Unwrap {
                input: Box::new(self.op(depth)?),
                attr: self.u16()?,
            }),
            30 => Ok(OpKind::Top {
                input: Box::new(self.op(depth)?),
                from: self.scalar(depth)?,
                to: self.scalar(depth)?,
                by: self.ords()?,
                ord: self.optional_ord()?,
            }),
            23 => Ok(OpKind::DeltaInsert {
                rel: RelId(self.u32()?),
                input: Box::new(self.op(depth)?),
            }),
            24 => Ok(OpKind::DeltaUnion {
                rel: RelId(self.u32()?),
                input: Box::new(self.op(depth)?),
            }),
            25 => Ok(OpKind::DeltaMinus {
                rel: RelId(self.u32()?),
                input: Box::new(self.op(depth)?),
            }),
            26 => Ok(OpKind::DeltaDelete {
                rel: RelId(self.u32()?),
                pred: self.boolean(depth)?,
            }),
            27 => Ok(OpKind::DeltaUpdate {
                rel: RelId(self.u32()?),
                pred: self.boolean(depth)?,
                sets: self.sets(depth)?,
            }),
            28 => Ok(OpKind::Replace {
                rel: RelId(self.u32()?),
                input: Box::new(self.op(depth)?),
            }),
            29 => {
                let n = self.count()?;
                let mut arms = Vec::with_capacity(n);
                for _ in 0..n {
                    arms.push(self.op(depth)?);
                }
                Ok(OpKind::MultiWrite { arms })
            }
            _ => Err(corrupt("operator tag")),
        }
    }

    fn bound_kind(&mut self, depth: u32) -> Result<BoundKind> {
        match self.u8()? {
            1 => Ok(BoundKind::Get {
                rel: RelId(self.u32()?),
            }),
            2 => Ok(BoundKind::Literal {
                rows: self.rows(depth)?,
            }),
            3 => Ok(BoundKind::Dee),
            4 => Ok(BoundKind::Dum),
            5 => Ok(BoundKind::Let {
                value: Box::new(self.bound(depth)?),
                body: Box::new(self.bound(depth)?),
            }),
            6 => Ok(BoundKind::WithRef { slot: self.u16()? }),
            7 => Ok(BoundKind::Project {
                input: Box::new(self.bound(depth)?),
                keep: self.ords()?,
            }),
            8 => Ok(BoundKind::Restrict {
                input: Box::new(self.bound(depth)?),
                pred: self.boolean(depth)?,
            }),
            9 => Ok(BoundKind::Rename {
                input: Box::new(self.bound(depth)?),
            }),
            10 => Ok(BoundKind::Join {
                left: Box::new(self.bound(depth)?),
                right: Box::new(self.bound(depth)?),
                on: self.pairs()?,
            }),
            11 => Ok(BoundKind::Times {
                left: Box::new(self.bound(depth)?),
                right: Box::new(self.bound(depth)?),
            }),
            12 => Ok(BoundKind::Union(
                Box::new(self.bound(depth)?),
                Box::new(self.bound(depth)?),
            )),
            13 => Ok(BoundKind::Minus(
                Box::new(self.bound(depth)?),
                Box::new(self.bound(depth)?),
            )),
            14 => Ok(BoundKind::Intersect(
                Box::new(self.bound(depth)?),
                Box::new(self.bound(depth)?),
            )),
            15 => Ok(BoundKind::Matching {
                left: Box::new(self.bound(depth)?),
                right: Box::new(self.bound(depth)?),
                on: self.pairs()?,
            }),
            16 => Ok(BoundKind::NotMatching {
                left: Box::new(self.bound(depth)?),
                right: Box::new(self.bound(depth)?),
                on: self.pairs()?,
            }),
            17 => Ok(BoundKind::Extend {
                input: Box::new(self.bound(depth)?),
                items: self.scalars(depth)?,
            }),
            31 => Ok(BoundKind::TClose {
                input: Box::new(self.bound(depth)?),
                from: self.u16()?,
                to: self.u16()?,
            }),
            18 => Ok(BoundKind::Summarize {
                input: Box::new(self.bound(depth)?),
                group: self.ords()?,
                aggs: self.aggs(depth)?,
            }),
            19 => Ok(BoundKind::Group {
                input: Box::new(self.bound(depth)?),
                cols: self.ords()?,
            }),
            20 => Ok(BoundKind::Ungroup {
                input: Box::new(self.bound(depth)?),
                attr: self.u16()?,
            }),
            21 => Ok(BoundKind::Wrap {
                input: Box::new(self.bound(depth)?),
                cols: self.ords()?,
            }),
            22 => Ok(BoundKind::Unwrap {
                input: Box::new(self.bound(depth)?),
                attr: self.u16()?,
            }),
            29 => Ok(BoundKind::Image),
            28 => Ok(BoundKind::Top {
                input: Box::new(self.bound(depth)?),
                from: self.scalar(depth)?,
                to: self.scalar(depth)?,
                by: self.ords()?,
                ord: self.optional_ord()?,
            }),
            23 => Ok(BoundKind::Insert {
                rel: RelId(self.u32()?),
                input: Box::new(self.bound(depth)?),
            }),
            24 => Ok(BoundKind::Delete {
                rel: RelId(self.u32()?),
                pred: self.boolean(depth)?,
            }),
            25 => Ok(BoundKind::Update {
                rel: RelId(self.u32()?),
                pred: self.boolean(depth)?,
                sets: self.sets(depth)?,
            }),
            26 => Ok(BoundKind::Assign {
                rel: RelId(self.u32()?),
                input: Box::new(self.bound(depth)?),
            }),
            27 => {
                let n = self.count()?;
                let mut arms = Vec::with_capacity(n);
                for _ in 0..n {
                    arms.push(self.bound(depth)?);
                }
                Ok(BoundKind::Writes { arms })
            }
            _ => Err(corrupt("operator tag")),
        }
    }

    fn boolean(&mut self, depth: u32) -> Result<BoundBool> {
        let depth = deepen(depth)?;
        match self.u8()? {
            1 => Ok(BoundBool::Lit(self.flag()?)),
            2 => Ok(BoundBool::Not(Box::new(self.boolean(depth)?))),
            3 => Ok(BoundBool::And(
                Box::new(self.boolean(depth)?),
                Box::new(self.boolean(depth)?),
            )),
            4 => Ok(BoundBool::Or(
                Box::new(self.boolean(depth)?),
                Box::new(self.boolean(depth)?),
            )),
            5 => Ok(BoundBool::Cmp(
                self.scalar(depth)?,
                cmp_op(self.u8()?)?,
                self.scalar(depth)?,
            )),
            6 => Ok(BoundBool::RelCmp(
                Box::new(self.bound(depth)?),
                rel_cmp_op(self.u8()?)?,
                Box::new(self.bound(depth)?),
            )),
            7 => Ok(BoundBool::Exists(Box::new(self.bound(depth)?))),
            10 => Ok(BoundBool::StartsWith(
                self.scalar(depth)?,
                self.scalar(depth)?,
            )),
            8 => Ok(BoundBool::Is {
                scrutinee: self.scalar(depth)?,
                type_id: self.u32()?,
                variant_ord: self.u32()?,
            }),
            9 => Ok(BoundBool::Case {
                scrutinee: self.scalar(depth)?,
                arms: self.arms(depth)?,
            }),
            _ => Err(corrupt("predicate tag")),
        }
    }

    fn scalar(&mut self, depth: u32) -> Result<BoundScalar> {
        let depth = deepen(depth)?;
        match self.u8()? {
            1 => Ok(BoundScalar::Attr(AttrRef {
                input: self.u16()?,
                ordinal: self.u16()?,
            })),
            2 => Ok(BoundScalar::Lit(self.value(depth)?)),
            3 => Ok(BoundScalar::Param(self.u32()?)),
            4 => Ok(BoundScalar::Selector {
                type_id: self.u32()?,
                arg: Box::new(self.scalar(depth)?),
            }),
            5 => Ok(BoundScalar::The(Box::new(self.scalar(depth)?))),
            6 => Ok(BoundScalar::Cast {
                ty: self.ty(depth)?,
                arg: Box::new(self.scalar(depth)?),
            }),
            7 => Ok(BoundScalar::Unary(
                unary_op(self.u8()?)?,
                Box::new(self.scalar(depth)?),
            )),
            8 => Ok(BoundScalar::Binary(
                bin_op(self.u8()?)?,
                Box::new(self.scalar(depth)?),
                Box::new(self.scalar(depth)?),
            )),
            9 => Ok(BoundScalar::If(
                Box::new(self.boolean(depth)?),
                Box::new(self.scalar(depth)?),
                Box::new(self.scalar(depth)?),
            )),
            10 => Ok(BoundScalar::Construct {
                type_id: self.u32()?,
                variant_ord: self.u32()?,
                fields: self.scalars(depth)?,
            }),
            11 => Ok(BoundScalar::Case {
                scrutinee: Box::new(self.scalar(depth)?),
                arms: self.arms(depth)?,
            }),
            12 => {
                let n = self.count()?;
                let mut attrs = Vec::with_capacity(n);
                let mut fields = Vec::with_capacity(n);
                for _ in 0..n {
                    let name = Ident::new(self.text()?).map_err(|_| corrupt("tuple field"))?;
                    let ty = self.ty(depth)?;
                    attrs.push((name, ty));
                    fields.push(self.scalar(depth)?);
                }
                let heading = Heading::try_new(attrs).map_err(|_| corrupt("tuple heading"))?;
                Ok(BoundScalar::Tuple { heading, fields })
            }
            13 => Ok(BoundScalar::Rel(Box::new(self.bound(depth)?))),
            _ => Err(corrupt("scalar tag")),
        }
    }

    fn value(&mut self, depth: u32) -> Result<Value> {
        let depth = deepen(depth)?;
        match self.u8()? {
            1 => Ok(Value::Bool(self.flag()?)),
            2 => Ok(Value::Int(self.i64()?)),
            3 => Ok(Value::Text(self.text()?)),
            4 => Ok(Value::Bytes(self.raw()?)),
            5 => Ok(Value::dec(self.i128()?, self.u8()?, self.u8()?)?),
            6 => {
                let n = self.count()?;
                let mut values = Vec::with_capacity(n);
                for _ in 0..n {
                    values.push(self.value(depth)?);
                }
                Ok(Value::Tuple(Tuple::new(values)))
            }
            7 => {
                let heading = self.heading(depth)?;
                let n = self.count()?;
                let mut tuples = Vec::with_capacity(n);
                for _ in 0..n {
                    let width = self.count()?;
                    let mut values = Vec::with_capacity(width);
                    for _ in 0..width {
                        values.push(self.value(depth)?);
                    }
                    tuples.push(Tuple::new(values));
                }
                Ok(Value::Relation(RelationValue::try_new(heading, tuples)?))
            }
            8 => Ok(Value::Nominal {
                type_id: self.u32()?,
                rep: Box::new(self.value(depth)?),
            }),
            9 => {
                let type_id = self.u32()?;
                let variant_ord = self.u32()?;
                let n = self.count()?;
                let mut fields = Vec::with_capacity(n);
                for _ in 0..n {
                    fields.push(self.value(depth)?);
                }
                Ok(Value::Sum {
                    type_id,
                    variant_ord,
                    fields: fields.into_boxed_slice(),
                })
            }
            _ => Err(corrupt("value tag")),
        }
    }

    fn rows(&mut self, depth: u32) -> Result<Vec<Vec<BoundScalar>>> {
        let n = self.count()?;
        let mut rows = Vec::with_capacity(n);
        for _ in 0..n {
            rows.push(self.scalars(depth)?);
        }
        Ok(rows)
    }

    fn scalars(&mut self, depth: u32) -> Result<Vec<BoundScalar>> {
        let n = self.count()?;
        let mut scalars = Vec::with_capacity(n);
        for _ in 0..n {
            scalars.push(self.scalar(depth)?);
        }
        Ok(scalars)
    }

    fn ords(&mut self) -> Result<Vec<u16>> {
        let n = self.count()?;
        let mut ords = Vec::with_capacity(n);
        for _ in 0..n {
            ords.push(self.u16()?);
        }
        Ok(ords)
    }

    fn pairs(&mut self) -> Result<Vec<(u16, u16)>> {
        let n = self.count()?;
        let mut pairs = Vec::with_capacity(n);
        for _ in 0..n {
            pairs.push((self.u16()?, self.u16()?));
        }
        Ok(pairs)
    }

    fn sets(&mut self, depth: u32) -> Result<Vec<(u16, BoundScalar)>> {
        let n = self.count()?;
        let mut sets = Vec::with_capacity(n);
        for _ in 0..n {
            sets.push((self.u16()?, self.scalar(depth)?));
        }
        Ok(sets)
    }

    fn aggs(&mut self, depth: u32) -> Result<Vec<BoundAgg>> {
        let n = self.count()?;
        let mut aggs = Vec::with_capacity(n);
        for _ in 0..n {
            let func = agg_func(self.u8()?)?;
            let arg = if self.flag()? {
                Some(self.scalar(depth)?)
            } else {
                None
            };
            aggs.push(BoundAgg { func, arg });
        }
        Ok(aggs)
    }

    fn arms(&mut self, depth: u32) -> Result<Vec<BoundCaseArm>> {
        let n = self.count()?;
        let mut arms = Vec::with_capacity(n);
        for _ in 0..n {
            let pattern = self.pattern(depth)?;
            let guard = if self.flag()? {
                Some(Box::new(self.boolean(depth)?))
            } else {
                None
            };
            let body = match self.u8()? {
                1 => BoundCaseBody::Scalar(Box::new(self.scalar(depth)?)),
                2 => BoundCaseBody::Bool(Box::new(self.boolean(depth)?)),
                _ => return Err(corrupt("case body tag")),
            };
            arms.push(BoundCaseArm {
                pattern,
                guard,
                body,
            });
        }
        Ok(arms)
    }

    fn pattern(&mut self, depth: u32) -> Result<BoundPattern> {
        let depth = deepen(depth)?;
        match self.u8()? {
            1 => Ok(BoundPattern::Wild),
            2 => Ok(BoundPattern::Bind(self.u16()?)),
            3 => Ok(BoundPattern::Variant {
                variant_ord: self.u32()?,
                fields: self.fields(depth)?,
            }),
            4 => Ok(BoundPattern::Tuple(self.fields(depth)?)),
            _ => Err(corrupt("pattern tag")),
        }
    }

    fn fields(&mut self, depth: u32) -> Result<Vec<BoundFieldPat>> {
        let n = self.count()?;
        let mut fields = Vec::with_capacity(n);
        for _ in 0..n {
            fields.push(BoundFieldPat {
                ordinal: self.u16()?,
                pat: Box::new(self.pattern(depth)?),
            });
        }
        Ok(fields)
    }
}

fn is_builtin(name: &str) -> bool {
    matches!(name, "Bool" | "Int" | "Text" | "Bytes")
}

fn builtin_tag(name: &str) -> u8 {
    match name {
        "Bool" => 1,
        "Int" => 2,
        "Text" => 3,
        "Bytes" => 4,
        _ => 0,
    }
}

fn builtin_ty(name: &'static str) -> TypeRef {
    TypeRef::named(Ident::builtin(name))
}

fn synthetic(index: u16) -> Result<Ident> {
    Ident::new(format!("v{index}")).map_err(|_| {
        Error::new(
            ErrorKind::Internal("synthetic attribute"),
            "synthetic attribute name was rejected",
        )
    })
}

fn cmp_tag(op: CmpOp) -> u8 {
    match op {
        CmpOp::Eq => 1,
        CmpOp::Ne => 2,
        CmpOp::Lt => 3,
        CmpOp::Le => 4,
        CmpOp::Gt => 5,
        CmpOp::Ge => 6,
    }
}

fn cmp_op(tag: u8) -> Result<CmpOp> {
    match tag {
        1 => Ok(CmpOp::Eq),
        2 => Ok(CmpOp::Ne),
        3 => Ok(CmpOp::Lt),
        4 => Ok(CmpOp::Le),
        5 => Ok(CmpOp::Gt),
        6 => Ok(CmpOp::Ge),
        _ => Err(corrupt("comparison tag")),
    }
}

fn rel_cmp_tag(op: RelCmpOp) -> u8 {
    match op {
        RelCmpOp::Eq => 1,
        RelCmpOp::Ne => 2,
        RelCmpOp::SubsetEq => 3,
        RelCmpOp::Subset => 4,
        RelCmpOp::SupersetEq => 5,
        RelCmpOp::Superset => 6,
    }
}

fn rel_cmp_op(tag: u8) -> Result<RelCmpOp> {
    match tag {
        1 => Ok(RelCmpOp::Eq),
        2 => Ok(RelCmpOp::Ne),
        3 => Ok(RelCmpOp::SubsetEq),
        4 => Ok(RelCmpOp::Subset),
        5 => Ok(RelCmpOp::SupersetEq),
        6 => Ok(RelCmpOp::Superset),
        _ => Err(corrupt("relation comparison tag")),
    }
}

fn bin_tag(op: BinOp) -> u8 {
    match op {
        BinOp::Add => 1,
        BinOp::Sub => 2,
        BinOp::Mul => 3,
        BinOp::Div => 4,
        BinOp::Concat => 5,
    }
}

fn bin_op(tag: u8) -> Result<BinOp> {
    match tag {
        1 => Ok(BinOp::Add),
        2 => Ok(BinOp::Sub),
        3 => Ok(BinOp::Mul),
        4 => Ok(BinOp::Div),
        5 => Ok(BinOp::Concat),
        _ => Err(corrupt("arithmetic tag")),
    }
}

fn unary_tag(op: UnaryOp) -> u8 {
    match op {
        UnaryOp::Neg => 1,
    }
}

fn unary_op(tag: u8) -> Result<UnaryOp> {
    match tag {
        1 => Ok(UnaryOp::Neg),
        _ => Err(corrupt("unary tag")),
    }
}

fn agg_tag(func: AggFunc) -> u8 {
    match func {
        AggFunc::Count => 1,
        AggFunc::Sum => 2,
        AggFunc::Min => 3,
        AggFunc::Max => 4,
        AggFunc::And => 5,
        AggFunc::Or => 6,
    }
}

fn agg_func(tag: u8) -> Result<AggFunc> {
    match tag {
        1 => Ok(AggFunc::Count),
        2 => Ok(AggFunc::Sum),
        3 => Ok(AggFunc::Min),
        4 => Ok(AggFunc::Max),
        5 => Ok(AggFunc::And),
        6 => Ok(AggFunc::Or),
        _ => Err(corrupt("aggregate tag")),
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_op, decode_pred, encode_op, encode_pred};
    use crate::ast::{AggFunc, BinOp, CmpOp, RelCmpOp, UnaryOp};
    use crate::error::ErrorKind;
    use crate::logical::{
        AttrRef, Bound, BoundAgg, BoundBool, BoundCaseArm, BoundCaseBody, BoundFieldPat, BoundKind,
        BoundPattern, BoundScalar, Op, OpKind, RelId,
    };
    use crate::value::{Heading, Ident, Tuple, TypeRef, Value};

    fn int_ty() -> TypeRef {
        TypeRef::named(Ident::builtin("Int"))
    }

    fn heading(types: &[TypeRef]) -> Heading {
        Heading::try_new(
            types
                .iter()
                .enumerate()
                .map(|(index, ty)| (Ident::new(format!("v{index}")).expect("name"), ty.clone()))
                .collect(),
        )
        .expect("heading")
    }

    fn named(name: &str, ty: TypeRef) -> Heading {
        Heading::try_new(vec![(Ident::new(name).expect("name"), ty)]).expect("heading")
    }

    fn op(heading: Heading, keys: Option<Vec<Vec<u16>>>, kind: OpKind) -> Op {
        Op {
            heading,
            keys,
            kind,
        }
    }

    fn bound(heading: Heading, keys: Option<Vec<Vec<u16>>>, kind: BoundKind) -> Bound {
        Bound {
            heading,
            keys,
            kind,
        }
    }

    fn dee() -> Op {
        op(Heading::empty(), Some(vec![vec![]]), OpKind::Dee)
    }

    fn roundtrip_op(op: &Op) {
        let bytes = encode_op(op).expect("encode");
        assert_eq!(decode_op(&bytes).expect("decode"), *op);
    }

    fn roundtrip_pred(pred: &BoundBool) {
        let bytes = encode_pred(pred).expect("encode");
        assert_eq!(decode_pred(&bytes).expect("decode"), *pred);
    }

    #[test]
    fn a_restrict_on_ordinal_zero_roundtrips_without_names() {
        let input = op(
            named("sno", int_ty()),
            Some(vec![vec![0]]),
            OpKind::Get { rel: RelId(15) },
        );
        let restricted = op(
            named("sno", int_ty()),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(input),
                pred: BoundBool::Cmp(
                    BoundScalar::Attr(AttrRef {
                        input: 0,
                        ordinal: 0,
                    }),
                    CmpOp::Eq,
                    BoundScalar::Lit(Value::Int(7)),
                ),
            },
        );
        let bytes = encode_op(&restricted).expect("encode");
        assert!(!bytes.windows(3).any(|window| window == b"sno"));
        let decoded = decode_op(&bytes).expect("decode");
        assert_eq!(decoded.heading.attrs()[0].name.as_str(), "v0");
        assert_eq!(decoded.heading.attrs()[0].ty, int_ty());
        assert_eq!(decoded.heading.attrs()[0].ordinal, 0);
        match decoded.kind {
            OpKind::Restrict { pred, .. } => {
                assert!(matches!(
                    pred,
                    BoundBool::Cmp(
                        BoundScalar::Attr(AttrRef {
                            input: 0,
                            ordinal: 0
                        }),
                        CmpOp::Eq,
                        BoundScalar::Lit(Value::Int(7))
                    )
                ));
            }
            other => panic!("restrict, got {other:?}"),
        }
        let stable = op(
            heading(&[int_ty()]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(op(
                    heading(&[int_ty()]),
                    Some(vec![vec![0]]),
                    OpKind::Get { rel: RelId(15) },
                )),
                pred: BoundBool::Cmp(
                    BoundScalar::Attr(AttrRef {
                        input: 0,
                        ordinal: 0,
                    }),
                    CmpOp::Eq,
                    BoundScalar::Lit(Value::Text("sno".to_owned())),
                ),
            },
        );
        let bytes = encode_op(&stable).expect("encode");
        assert!(bytes.windows(3).any(|window| window == b"sno"));
        roundtrip_op(&stable);
    }

    #[test]
    fn an_inclusion_of_two_projections_roundtrips() {
        let project = |rel: u32| {
            bound(
                heading(&[int_ty()]),
                Some(vec![vec![0]]),
                BoundKind::Project {
                    input: Box::new(bound(
                        heading(&[int_ty(), int_ty()]),
                        Some(vec![vec![0]]),
                        BoundKind::Get { rel: RelId(rel) },
                    )),
                    keep: vec![0],
                },
            )
        };
        roundtrip_pred(&BoundBool::RelCmp(
            Box::new(project(15)),
            RelCmpOp::SubsetEq,
            Box::new(project(16)),
        ));
    }

    #[test]
    fn a_join_view_roundtrips() {
        let side = |rel: u32| {
            op(
                heading(&[int_ty()]),
                Some(vec![vec![0]]),
                OpKind::Get { rel: RelId(rel) },
            )
        };
        roundtrip_op(&op(
            heading(&[int_ty()]),
            Some(vec![vec![0]]),
            OpKind::Join {
                left: Box::new(side(15)),
                right: Box::new(side(16)),
                on: vec![(0, 0)],
            },
        ));
    }

    #[test]
    fn a_type_constraint_roundtrips_construct_case_and_is() {
        let value = BoundScalar::Attr(AttrRef {
            input: 1,
            ordinal: 0,
        });
        roundtrip_pred(&BoundBool::And(
            Box::new(BoundBool::Not(Box::new(BoundBool::Lit(false)))),
            Box::new(BoundBool::Or(
                Box::new(BoundBool::Is {
                    scrutinee: value.clone(),
                    type_id: 100,
                    variant_ord: 1,
                }),
                Box::new(BoundBool::Case {
                    scrutinee: value,
                    arms: vec![BoundCaseArm {
                        pattern: BoundPattern::Variant {
                            variant_ord: 1,
                            fields: vec![BoundFieldPat {
                                ordinal: 0,
                                pat: Box::new(BoundPattern::Bind(0)),
                            }],
                        },
                        guard: Some(Box::new(BoundBool::Lit(true))),
                        body: BoundCaseBody::Bool(Box::new(BoundBool::Cmp(
                            BoundScalar::Construct {
                                type_id: 100,
                                variant_ord: 0,
                                fields: vec![BoundScalar::Lit(Value::Int(1))],
                            },
                            CmpOp::Eq,
                            BoundScalar::Cast {
                                ty: TypeRef::dec(10, 2).expect("dec"),
                                arg: Box::new(BoundScalar::Lit(Value::Int(1))),
                            },
                        ))),
                    }],
                }),
            )),
        ));
        roundtrip_pred(&BoundBool::Exists(Box::new(bound(
            Heading::empty(),
            None,
            BoundKind::Dum,
        ))));
    }

    #[test]
    fn a_different_version_byte_is_unsupported() {
        let err = decode_op(&[2, 1]).expect_err("version");
        assert!(matches!(
            err.kind,
            ErrorKind::UnsupportedVersion { found: 2 }
        ));
        let err = decode_pred(&[9]).expect_err("version");
        assert!(matches!(
            err.kind,
            ErrorKind::UnsupportedVersion { found: 9 }
        ));
        assert!(matches!(
            decode_op(&[1]).expect_err("short").kind,
            ErrorKind::Corruption { .. }
        ));
    }

    #[test]
    fn operators_and_a_general_predicate_roundtrip() {
        let empty = Heading::empty();
        let child = || Box::new(dee());
        let kinds = [
            OpKind::Get { rel: RelId(3) },
            OpKind::Literal {
                rows: vec![vec![BoundScalar::Param(0)]],
            },
            OpKind::Dee,
            OpKind::Dum,
            OpKind::Let {
                value: child(),
                body: Box::new(op(empty.clone(), None, OpKind::WithRef { slot: 0 })),
            },
            OpKind::Project {
                input: child(),
                keep: Vec::new(),
            },
            OpKind::Restrict {
                input: child(),
                pred: BoundBool::Lit(true),
            },
            OpKind::Rename { input: child() },
            OpKind::Join {
                left: child(),
                right: child(),
                on: Vec::new(),
            },
            OpKind::Times {
                left: child(),
                right: child(),
            },
            OpKind::Union(child(), child()),
            OpKind::Minus(child(), child()),
            OpKind::Intersect(child(), child()),
            OpKind::Matching {
                left: child(),
                right: child(),
                on: Vec::new(),
            },
            OpKind::NotMatching {
                left: child(),
                right: child(),
                on: Vec::new(),
            },
            OpKind::Extend {
                input: child(),
                items: vec![BoundScalar::Unary(
                    UnaryOp::Neg,
                    Box::new(BoundScalar::Lit(Value::Int(1))),
                )],
            },
            OpKind::Summarize {
                input: child(),
                group: Vec::new(),
                aggs: vec![BoundAgg {
                    func: AggFunc::Count,
                    arg: None,
                }],
            },
            OpKind::Group {
                input: child(),
                cols: Vec::new(),
            },
            OpKind::TClose {
                input: child(),
                from: 0,
                to: 1,
            },
            OpKind::Ungroup {
                input: child(),
                attr: 0,
            },
            OpKind::Wrap {
                input: child(),
                cols: Vec::new(),
            },
            OpKind::Unwrap {
                input: child(),
                attr: 0,
            },
            OpKind::Top {
                input: child(),
                from: BoundScalar::Lit(Value::Int(0)),
                to: BoundScalar::Lit(Value::Int(1)),
                by: vec![0],
                ord: Some(1),
            },
            OpKind::DeltaInsert {
                rel: RelId(4),
                input: child(),
            },
            OpKind::DeltaUnion {
                rel: RelId(4),
                input: child(),
            },
            OpKind::DeltaMinus {
                rel: RelId(4),
                input: child(),
            },
            OpKind::DeltaDelete {
                rel: RelId(4),
                pred: BoundBool::Lit(true),
            },
            OpKind::DeltaUpdate {
                rel: RelId(4),
                pred: BoundBool::Lit(true),
                sets: vec![(0, BoundScalar::Lit(Value::Int(1)))],
            },
            OpKind::Replace {
                rel: RelId(4),
                input: child(),
            },
            OpKind::MultiWrite { arms: vec![dee()] },
        ];
        for kind in kinds {
            roundtrip_op(&op(empty.clone(), None, kind));
        }
        roundtrip_pred(&BoundBool::Cmp(
            BoundScalar::Binary(
                BinOp::Concat,
                Box::new(BoundScalar::Lit(Value::Text("a".to_owned()))),
                Box::new(BoundScalar::Lit(Value::Bytes(vec![0, 255]))),
            ),
            CmpOp::Ne,
            BoundScalar::Selector {
                type_id: 20,
                arg: Box::new(BoundScalar::The(Box::new(BoundScalar::Lit(Value::Bool(
                    true,
                ))))),
            },
        ));
        let rel = crate::value::RelationValue::try_new(
            heading(&[int_ty()]),
            [Tuple::new(vec![Value::Int(1)])],
        )
        .expect("relation");
        roundtrip_pred(&BoundBool::Cmp(
            BoundScalar::Lit(Value::Relation(rel)),
            CmpOp::Eq,
            BoundScalar::Lit(Value::Sum {
                type_id: 100,
                variant_ord: 1,
                fields: Box::new([Value::Nominal {
                    type_id: 30,
                    rep: Box::new(Value::Dec {
                        minor: 250,
                        precision: 10,
                        scale: 2,
                    }),
                }]),
            }),
        ));
        roundtrip_pred(&BoundBool::RelCmp(
            Box::new(bound(
                empty.clone(),
                None,
                BoundKind::Insert {
                    rel: RelId(1),
                    input: Box::new(bound(empty.clone(), None, BoundKind::Dum)),
                },
            )),
            RelCmpOp::Eq,
            Box::new(bound(
                empty,
                None,
                BoundKind::Writes {
                    arms: vec![bound(
                        Heading::empty(),
                        None,
                        BoundKind::Assign {
                            rel: RelId(2),
                            input: Box::new(bound(Heading::empty(), None, BoundKind::Dee)),
                        },
                    )],
                },
            )),
        ));
    }
}
