//! Bound algebra. Bind names to ordinals and infer the keys those ordinals preserve.
//!
//! [`Bound`] keeps sugar writes (`Insert`, `Delete`, `Update`, `Assign`, `Writes`).
//! [`Op`] is the form after lowering. [`rewrite`] simplifies it. Query arms match.
//! `WITH` is [`BoundKind::Let`]:
//! the design operator list has no `Let`, and a value must still be evaluated when
//! the body never names it. `Let` is not in the key table, so its keys are unknown.

#![cfg_attr(not(test), allow(dead_code))]

mod bind;
mod codec;
mod image;
mod keys;
mod lower;
mod rewrite;
mod types;

pub(crate) use bind::{
    bind_constraint, bind_database_constraint, bind_query, bind_query_infer, bind_writes,
    bind_writes_infer, check_operator,
};
pub(crate) use codec::{decode_op, decode_pred, encode_op, encode_pred};
pub(crate) use image::{
    ImagePlan, image_plan, reads_stored_agg, reads_stored_bool, reads_stored_scalar,
};
pub(crate) use lower::lower;
// The physical planner is the first non-test caller.
#[cfg_attr(not(test), allow(unused_imports))]
pub(crate) use rewrite::rewrite;
pub(crate) use types::{Decl, Instantiation, TypeEnv};

use crate::ast::{AggFunc, BinOp, CmpOp, RelCmpOp, UnaryOp};
use crate::value::{Heading, Ident, TypeRef, Value};

/// Catalog identity of a stored relation. Not a `WITH` binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RelId(pub u32);

/// Where an attribute or binder is read.
///
/// Input 0 is the current tuple. Input 1 is the binders of the enclosing `CASE`
/// arms, outer arms first. A deeper input would be correlation, which bind rejects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AttrRef {
    pub(crate) input: u16,
    pub(crate) ordinal: u16,
}

/// A scalar after names have been resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BoundScalar {
    Attr(AttrRef),
    Lit(Value),
    /// `$1` is [`BoundScalar::Param`]`(0)`.
    Param(u32),
    Selector {
        type_id: u32,
        arg: Box<BoundScalar>,
    },
    The(Box<BoundScalar>),
    /// `DEC(p, s)` has no catalog type id, so the target stays a [`TypeRef`].
    Cast {
        ty: TypeRef,
        arg: Box<BoundScalar>,
    },
    Unary(UnaryOp, Box<BoundScalar>),
    Binary(BinOp, Box<BoundScalar>, Box<BoundScalar>),
    If(Box<BoundBool>, Box<BoundScalar>, Box<BoundScalar>),
    Construct {
        type_id: u32,
        variant_ord: u32,
        /// Fields in declaration order.
        fields: Vec<BoundScalar>,
    },
    Case {
        scrutinee: Box<BoundScalar>,
        arms: Vec<BoundCaseArm>,
    },
    /// `TUPLE { … }` in heading order.
    Tuple {
        /// Field names and types.
        heading: Heading,
        /// One scalar per attribute.
        fields: Vec<BoundScalar>,
    },
    /// A relation-valued scalar, including an image.
    Rel(Box<Bound>),
}

/// One `CASE` arm. Binders in `pattern` are in scope for `guard` and `body` only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoundCaseArm {
    pub(crate) pattern: BoundPattern,
    pub(crate) guard: Option<Box<BoundBool>>,
    pub(crate) body: BoundCaseBody,
}

/// Arm result. One `CASE` does not mix the two.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BoundCaseBody {
    Scalar(Box<BoundScalar>),
    Bool(Box<BoundBool>),
}

/// A pattern. Field ordinals are declaration order for a variant and heading order for a tuple.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BoundPattern {
    Wild,
    /// Binder slot in the arm's input-1 vector.
    Bind(u16),
    Variant {
        variant_ord: u32,
        fields: Vec<BoundFieldPat>,
    },
    Tuple(Vec<BoundFieldPat>),
}

/// One field of a variant or tuple pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoundFieldPat {
    pub(crate) ordinal: u16,
    pub(crate) pat: Box<BoundPattern>,
}

/// A predicate. The same shape encodes a type constraint and a general boolean.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BoundBool {
    Lit(bool),
    Not(Box<BoundBool>),
    And(Box<BoundBool>, Box<BoundBool>),
    Or(Box<BoundBool>, Box<BoundBool>),
    Cmp(BoundScalar, CmpOp, BoundScalar),
    RelCmp(Box<Bound>, RelCmpOp, Box<Bound>),
    Exists(Box<Bound>),
    /// `value STARTS_WITH prefix`.
    StartsWith(BoundScalar, BoundScalar),
    Is {
        scrutinee: BoundScalar,
        type_id: u32,
        variant_ord: u32,
    },
    Case {
        scrutinee: BoundScalar,
        arms: Vec<BoundCaseArm>,
    },
}

/// One aggregate. The result name lives on the operator heading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoundAgg {
    pub(crate) func: AggFunc,
    pub(crate) arg: Option<BoundScalar>,
}

/// Bind output. `keys` is filled by key inference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Bound {
    pub(crate) heading: Heading,
    /// `None` means the keys are unknown.
    pub(crate) keys: Option<Vec<Vec<u16>>>,
    pub(crate) kind: BoundKind,
}

/// Query arms match [`OpKind`]. Writes stay sugar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BoundKind {
    Get {
        rel: RelId,
    },
    /// Rows are scalars in heading order. A field may be `$1` or `1 + 2`, so this
    /// is not `Vec<Tuple>` until execution.
    Literal {
        rows: Vec<Vec<BoundScalar>>,
    },
    Dee,
    Dum,
    /// `WITH`. See the module note. `WithRef::slot` indexes the `Let` stack.
    Let {
        value: Box<Bound>,
        body: Box<Bound>,
    },
    WithRef {
        slot: u16,
    },
    Project {
        input: Box<Bound>,
        keep: Vec<u16>,
    },
    Restrict {
        input: Box<Bound>,
        pred: BoundBool,
    },
    Rename {
        input: Box<Bound>,
    },
    Join {
        left: Box<Bound>,
        right: Box<Bound>,
        on: Vec<(u16, u16)>,
    },
    Times {
        left: Box<Bound>,
        right: Box<Bound>,
    },
    Union(Box<Bound>, Box<Bound>),
    Minus(Box<Bound>, Box<Bound>),
    Intersect(Box<Bound>, Box<Bound>),
    Matching {
        left: Box<Bound>,
        right: Box<Bound>,
        on: Vec<(u16, u16)>,
    },
    NotMatching {
        left: Box<Bound>,
        right: Box<Bound>,
        on: Vec<(u16, u16)>,
    },
    Extend {
        input: Box<Bound>,
        items: Vec<BoundScalar>,
    },
    Summarize {
        input: Box<Bound>,
        group: Vec<u16>,
        aggs: Vec<BoundAgg>,
    },
    /// Transitive closure. `from` and `to` are the edge ends. Keys stay unknown.
    TClose {
        input: Box<Bound>,
        from: u16,
        to: u16,
    },
    Group {
        input: Box<Bound>,
        cols: Vec<u16>,
    },
    Ungroup {
        input: Box<Bound>,
        attr: u16,
    },
    Wrap {
        input: Box<Bound>,
        cols: Vec<u16>,
    },
    Unwrap {
        input: Box<Bound>,
        attr: u16,
    },
    /// `TUPLE` in relation position. The heading is the current tuple's heading.
    Image,
    /// Positions `from + 1` through `to` of the order `by`. `ord` is the new attribute.
    Top {
        input: Box<Bound>,
        from: BoundScalar,
        to: BoundScalar,
        by: Vec<u16>,
        ord: Option<u16>,
    },
    Insert {
        rel: RelId,
        input: Box<Bound>,
    },
    Delete {
        rel: RelId,
        pred: BoundBool,
    },
    Update {
        rel: RelId,
        pred: BoundBool,
        sets: Vec<(u16, BoundScalar)>,
    },
    Assign {
        rel: RelId,
        input: Box<Bound>,
    },
    Writes {
        arms: Vec<Bound>,
    },
}

/// Lower output. Executing it is a later pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Op {
    pub(crate) heading: Heading,
    pub(crate) keys: Option<Vec<Vec<u16>>>,
    pub(crate) kind: OpKind,
}

/// Query arms match [`BoundKind`]. Delta arms exist only after lowering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OpKind {
    Get {
        rel: RelId,
    },
    Literal {
        rows: Vec<Vec<BoundScalar>>,
    },
    Dee,
    Dum,
    Let {
        value: Box<Op>,
        body: Box<Op>,
    },
    WithRef {
        slot: u16,
    },
    Project {
        input: Box<Op>,
        keep: Vec<u16>,
    },
    Restrict {
        input: Box<Op>,
        pred: BoundBool,
    },
    Rename {
        input: Box<Op>,
    },
    Join {
        left: Box<Op>,
        right: Box<Op>,
        on: Vec<(u16, u16)>,
    },
    Times {
        left: Box<Op>,
        right: Box<Op>,
    },
    Union(Box<Op>, Box<Op>),
    Minus(Box<Op>, Box<Op>),
    Intersect(Box<Op>, Box<Op>),
    Matching {
        left: Box<Op>,
        right: Box<Op>,
        on: Vec<(u16, u16)>,
    },
    NotMatching {
        left: Box<Op>,
        right: Box<Op>,
        on: Vec<(u16, u16)>,
    },
    Extend {
        input: Box<Op>,
        items: Vec<BoundScalar>,
    },
    Summarize {
        input: Box<Op>,
        group: Vec<u16>,
        aggs: Vec<BoundAgg>,
    },
    /// Transitive closure. `from` and `to` are the edge ends. Keys stay unknown.
    TClose {
        input: Box<Op>,
        from: u16,
        to: u16,
    },
    Group {
        input: Box<Op>,
        cols: Vec<u16>,
    },
    Ungroup {
        input: Box<Op>,
        attr: u16,
    },
    Wrap {
        input: Box<Op>,
        cols: Vec<u16>,
    },
    Unwrap {
        input: Box<Op>,
        attr: u16,
    },
    /// Positions `from + 1` through `to` of the order `by`. `ord` is the new attribute.
    Top {
        input: Box<Op>,
        from: BoundScalar,
        to: BoundScalar,
        by: Vec<u16>,
        ord: Option<u16>,
    },
    DeltaInsert {
        rel: RelId,
        input: Box<Op>,
    },
    DeltaUnion {
        rel: RelId,
        input: Box<Op>,
    },
    DeltaMinus {
        rel: RelId,
        input: Box<Op>,
    },
    DeltaDelete {
        rel: RelId,
        pred: BoundBool,
    },
    DeltaUpdate {
        rel: RelId,
        pred: BoundBool,
        sets: Vec<(u16, BoundScalar)>,
    },
    Replace {
        rel: RelId,
        input: Box<Op>,
    },
    MultiWrite {
        arms: Vec<Op>,
    },
}

/// A stored relation the binder can see. Views are inlined from `view`.
#[derive(Clone, Debug)]
pub(crate) struct StoredRel {
    pub(crate) id: RelId,
    pub(crate) heading: Heading,
    pub(crate) kind: RelKind,
    pub(crate) view: Option<crate::ast::RelExpr>,
    /// Declared candidate keys, as heading ordinals. Empty means none were declared.
    pub(crate) keys: Vec<Vec<u16>>,
}

/// What a catalog name denotes. `WITH` bindings are not stored here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelKind {
    Base,
    View,
    System,
}

/// A read-only operator. Calls are inlined at bind, so this is not a bound blob.
#[derive(Clone, Debug)]
pub(crate) struct Operator {
    pub(crate) params: Vec<(Ident, TypeRef)>,
    pub(crate) returns: crate::ast::OperatorReturn,
    pub(crate) body: crate::ast::OperatorBody,
}

/// Hand-built catalog for bind. This is not the checked builder's heading map.
#[derive(Clone, Debug)]
pub(crate) struct CatalogSnapshot {
    pub(crate) rels: std::collections::BTreeMap<Ident, StoredRel>,
    pub(crate) types: TypeEnv,
    /// Type of `$1`, `$2`, … . Index 0 is `$1`.
    pub(crate) params: Vec<TypeRef>,
    pub(crate) operators: std::collections::BTreeMap<Ident, Operator>,
}

impl CatalogSnapshot {
    pub(crate) fn new() -> Self {
        Self {
            rels: std::collections::BTreeMap::new(),
            types: TypeEnv::new(),
            params: Vec::new(),
            operators: std::collections::BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_op(kind: OpKind) -> Op {
        Op {
            heading: Heading::empty(),
            keys: None,
            kind,
        }
    }

    #[test]
    fn every_op_arm_can_be_built() {
        let leaf = || Box::new(empty_op(OpKind::Dum));
        let pred = BoundBool::Lit(true);
        let ops = [
            empty_op(OpKind::Get { rel: RelId(1) }),
            empty_op(OpKind::Literal { rows: Vec::new() }),
            empty_op(OpKind::Dee),
            empty_op(OpKind::Dum),
            empty_op(OpKind::Let {
                value: leaf(),
                body: leaf(),
            }),
            empty_op(OpKind::WithRef { slot: 0 }),
            empty_op(OpKind::Project {
                input: leaf(),
                keep: Vec::new(),
            }),
            empty_op(OpKind::Restrict {
                input: leaf(),
                pred: pred.clone(),
            }),
            empty_op(OpKind::Rename { input: leaf() }),
            empty_op(OpKind::Join {
                left: leaf(),
                right: leaf(),
                on: Vec::new(),
            }),
            empty_op(OpKind::Times {
                left: leaf(),
                right: leaf(),
            }),
            empty_op(OpKind::Union(leaf(), leaf())),
            empty_op(OpKind::Minus(leaf(), leaf())),
            empty_op(OpKind::Intersect(leaf(), leaf())),
            empty_op(OpKind::Matching {
                left: leaf(),
                right: leaf(),
                on: Vec::new(),
            }),
            empty_op(OpKind::NotMatching {
                left: leaf(),
                right: leaf(),
                on: Vec::new(),
            }),
            empty_op(OpKind::Extend {
                input: leaf(),
                items: Vec::new(),
            }),
            empty_op(OpKind::Summarize {
                input: leaf(),
                group: Vec::new(),
                aggs: Vec::new(),
            }),
            empty_op(OpKind::Group {
                input: leaf(),
                cols: Vec::new(),
            }),
            empty_op(OpKind::TClose {
                input: leaf(),
                from: 0,
                to: 1,
            }),
            empty_op(OpKind::Ungroup {
                input: leaf(),
                attr: 0,
            }),
            empty_op(OpKind::Wrap {
                input: leaf(),
                cols: Vec::new(),
            }),
            empty_op(OpKind::Unwrap {
                input: leaf(),
                attr: 0,
            }),
            empty_op(OpKind::Top {
                input: leaf(),
                from: crate::logical::BoundScalar::Lit(crate::value::Value::Int(0)),
                to: crate::logical::BoundScalar::Lit(crate::value::Value::Int(0)),
                by: Vec::new(),
                ord: None,
            }),
            empty_op(OpKind::DeltaInsert {
                rel: RelId(1),
                input: leaf(),
            }),
            empty_op(OpKind::DeltaUnion {
                rel: RelId(1),
                input: leaf(),
            }),
            empty_op(OpKind::DeltaMinus {
                rel: RelId(1),
                input: leaf(),
            }),
            empty_op(OpKind::DeltaDelete {
                rel: RelId(1),
                pred: pred.clone(),
            }),
            empty_op(OpKind::DeltaUpdate {
                rel: RelId(1),
                pred,
                sets: Vec::new(),
            }),
            empty_op(OpKind::Replace {
                rel: RelId(1),
                input: leaf(),
            }),
            empty_op(OpKind::MultiWrite { arms: Vec::new() }),
        ];
        assert_eq!(ops.len(), 31);
    }
}
