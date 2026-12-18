//! Bind a surface tree to [`Bound`](super::Bound). No pager and no `Delta*` arms.
//!
//! Headings are computed bottom-up. `ALL BUT` becomes an ordinal list. A guard
//! does not cover a variant. `$1` is parameter 0. `:name` takes the next slot
//! after the highest `$n`.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{
    AggFunc, AggItem, BinOp, BoolExpr, CaseArm, CaseBody, FieldPat, OperatorBody, OperatorReturn,
    Pattern, ProjectList, RelExpr, ScalarExpr, TupleLit, UnaryOp, Write,
};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::MAX_VIEW_INLINE;
use crate::value::{Heading, Ident, TypeRef, Value};

use super::types::{Decl, Instantiation, TypeEnv, applied};
use super::{
    AttrRef, Bound, BoundAgg, BoundBool, BoundCaseArm, BoundCaseBody, BoundFieldPat, BoundKind,
    BoundPattern, BoundScalar, CatalogSnapshot, Operator, RelKind, StoredRel,
};

const MAX_BIND_DEPTH: u32 = 256;

/// `$n` as a zero-based slot. `$1` is 0. `$0` is a type error.
pub(crate) fn param_slot(source: u32) -> Result<u32> {
    source
        .checked_sub(1)
        .ok_or_else(|| type_err("$0 is not a parameter"))
}

/// Bind a query. Instantiations created here stay in `snap.types`.
pub(crate) fn bind_query(snap: &mut CatalogSnapshot, expr: &RelExpr) -> Result<Bound> {
    let mut named = BTreeMap::new();
    let mut ctx = open(snap, &mut named, initial_named(max_param_rel(expr)?)?);
    ctx.bind_rel(expr, 0)
}

/// Bind one write statement. Several arms are simultaneous. Sugar is kept.
pub(crate) fn bind_writes(snap: &mut CatalogSnapshot, writes: &[Write]) -> Result<Bound> {
    bind_writes_with(snap, writes, None)
}

/// [`bind_writes`] that fills parameter slots from `CAST` and from a known other side.
pub(crate) fn bind_writes_infer(
    snap: &mut CatalogSnapshot,
    writes: &[Write],
) -> Result<(Bound, Vec<TypeRef>)> {
    let mut slots = Vec::new();
    let bound = bind_writes_with(snap, writes, Some(&mut slots))?;
    Ok((bound, concrete_slots(slots)?))
}

fn bind_writes_with(
    snap: &mut CatalogSnapshot,
    writes: &[Write],
    slots: Option<&mut Vec<Option<TypeRef>>>,
) -> Result<Bound> {
    if writes.is_empty() {
        return Err(type_err("a statement needs a target"));
    }
    let mut named = BTreeMap::new();
    let next_named = initial_named(max_param_writes(writes)?)?;
    let mut ctx = Ctx {
        rels: &snap.rels,
        types: &mut snap.types,
        params: &snap.params,
        named: &mut named,
        next_named,
        withs: Vec::new(),
        views: Vec::new(),
        operators: &snap.operators,
        op_stack: Vec::new(),
        op_params: Vec::new(),
        local: false,
        heading: None,
        binders: Vec::new(),
        outers: Vec::new(),
        inferred: slots,
    };
    let mut seen = BTreeSet::new();
    let mut arms = Vec::with_capacity(writes.len());
    for write in writes {
        let name = write_target(write);
        if !seen.insert(name.clone()) {
            return Err(type_err(format!("duplicate target `{name}`")));
        }
        arms.push(ctx.bind_write(write, 0)?);
    }
    if arms.len() == 1 {
        let Some(arm) = arms.pop() else {
            return Err(internal("write arm"));
        };
        return Ok(arm);
    }
    Ok(finished(Heading::empty(), BoundKind::Writes { arms }))
}

/// [`bind_query`] that fills parameter slots from `CAST` and from a known other side.
pub(crate) fn bind_query_infer(
    snap: &mut CatalogSnapshot,
    expr: &RelExpr,
) -> Result<(Bound, Vec<TypeRef>)> {
    let mut named = BTreeMap::new();
    let mut slots = Vec::new();
    let next_named = initial_named(max_param_rel(expr)?)?;
    let mut ctx = Ctx {
        rels: &snap.rels,
        types: &mut snap.types,
        params: &snap.params,
        named: &mut named,
        next_named,
        withs: Vec::new(),
        views: Vec::new(),
        operators: &snap.operators,
        op_stack: Vec::new(),
        op_params: Vec::new(),
        local: false,
        heading: None,
        binders: Vec::new(),
        outers: Vec::new(),
        inferred: Some(&mut slots),
    };
    let bound = ctx.bind_rel(expr, 0)?;
    drop(ctx);
    Ok((bound, concrete_slots(slots)?))
}

/// Bind a possrep or sum constraint. `value` is the only binder. Relations are rejected.
pub(crate) fn bind_constraint(
    types: &mut TypeEnv,
    value_ty: &TypeRef,
    expr: &BoolExpr,
) -> Result<BoundBool> {
    let rels = BTreeMap::new();
    let operators = BTreeMap::new();
    let params = Vec::new();
    let mut named = BTreeMap::new();
    let mut ctx = Ctx {
        rels: &rels,
        types,
        params: &params,
        named: &mut named,
        next_named: initial_named(max_param_bool(expr)?)?,
        withs: Vec::new(),
        views: Vec::new(),
        operators: &operators,
        op_stack: Vec::new(),
        op_params: Vec::new(),
        local: true,
        heading: None,
        binders: vec![(Ident::builtin("value"), value_ty.clone())],
        outers: Vec::new(),
        inferred: None,
    };
    ctx.bind_bool(expr, 0)
}

/// Bind a database constraint. Relation comparisons are legal here.
pub(crate) fn bind_database_constraint(
    snap: &mut CatalogSnapshot,
    expr: &BoolExpr,
) -> Result<BoundBool> {
    let rels = snap.rels.clone();
    let operators = snap.operators.clone();
    let params = Vec::new();
    let mut named = BTreeMap::new();
    let mut ctx = Ctx {
        rels: &rels,
        types: &mut snap.types,
        params: &params,
        named: &mut named,
        next_named: initial_named(max_param_bool(expr)?)?,
        withs: Vec::new(),
        views: Vec::new(),
        operators: &operators,
        op_stack: Vec::new(),
        op_params: Vec::new(),
        local: false,
        heading: None,
        binders: Vec::new(),
        outers: Vec::new(),
        inferred: None,
    };
    ctx.bind_bool(expr, 0)
}

/// Type-check an operator already stored in `snap.operators`.
///
/// The name is pushed once, so a call in the body sees it as recursive. Parameter
/// placeholders are discarded with this check and do not enter a query plan.
pub(crate) fn check_operator(snap: &mut CatalogSnapshot, name: &Ident) -> Result<()> {
    let op = snap
        .operators
        .get(name)
        .cloned()
        .ok_or_else(|| type_err(format!("unknown operator `{name}`")))?;
    let max = match &op.body {
        OperatorBody::Scalar(expr) => max_param_scalar(expr)?,
        OperatorBody::Bool(expr) => max_param_bool(expr)?,
        OperatorBody::Rel(expr) => max_param_rel(expr)?,
    };
    let mut named = BTreeMap::new();
    let mut ctx = open(snap, &mut named, initial_named(max)?);
    ctx.op_stack.push(name.clone());
    let mut placeholders = Vec::with_capacity(op.params.len());
    for (index, (param, ty)) in op.params.iter().enumerate() {
        let slot = u32::try_from(index).map_err(|_| type_err("parameter index overflow"))?;
        placeholders.push((param.clone(), BoundScalar::Param(slot), ty.clone()));
    }
    ctx.op_params = placeholders;
    match &op.body {
        OperatorBody::Scalar(expr) => {
            let (_, ty) = ctx.bind_scalar(expr, 0)?;
            let OperatorReturn::Scalar(expected) = &op.returns else {
                return Err(internal("operator return"));
            };
            if &ty != expected {
                return Err(type_err(format!(
                    "operator `{name}` returns `{}`",
                    type_label(expected)
                )));
            }
        }
        OperatorBody::Bool(expr) => {
            ctx.bind_bool(expr, 0)?;
        }
        OperatorBody::Rel(expr) => {
            let bound = ctx.bind_rel(expr, 0)?;
            let OperatorReturn::Relation(heading) = &op.returns else {
                return Err(internal("operator return"));
            };
            if &bound.heading != heading {
                return Err(type_err(format!(
                    "operator `{name}` heading does not match its definition"
                )));
            }
        }
    }
    Ok(())
}

struct Ctx<'a> {
    rels: &'a BTreeMap<Ident, StoredRel>,
    types: &'a mut TypeEnv,
    params: &'a [TypeRef],
    named: &'a mut BTreeMap<Ident, u32>,
    /// Next slot for a first-seen `:name`. Starts one past the highest `$n`.
    next_named: u32,
    withs: Vec<(Ident, Heading)>,
    views: Vec<Ident>,
    operators: &'a BTreeMap<Ident, Operator>,
    op_stack: Vec<Ident>,
    /// Parameters of the operator whose body is being bound. They hide attributes.
    op_params: Vec<(Ident, BoundScalar, TypeRef)>,
    local: bool,
    heading: Option<Heading>,
    binders: Vec<(Ident, TypeRef)>,
    outers: Vec<Outer>,
    /// Filled by prepare. Absent when the caller already supplied parameter types.
    inferred: Option<&'a mut Vec<Option<TypeRef>>>,
}

struct Outer {
    heading: Option<Heading>,
    binders: Vec<Ident>,
}

struct PatBound {
    pat: BoundPattern,
    binders: Vec<(Ident, TypeRef)>,
    coverage: Coverage,
}

enum Coverage {
    Total,
    Variant(u32),
    Partial { variant: Option<u32> },
}

impl<'a> Ctx<'a> {
    fn bind_rel(&mut self, expr: &RelExpr, depth: u32) -> Result<Bound> {
        let depth = deepen(depth)?;
        match expr {
            RelExpr::Var(name) => self.bind_var(name, depth),
            RelExpr::Apply { name, args } => self.bind_rel_call(name, args, depth),
            RelExpr::Dee => Ok(finished(Heading::empty(), BoundKind::Dee)),
            RelExpr::Dum => Ok(finished(Heading::empty(), BoundKind::Dum)),
            RelExpr::Current => {
                let heading = self.current_heading()?;
                Ok(finished(heading, BoundKind::Image))
            }
            RelExpr::Literal { heading, tuples } => {
                self.bind_literal(heading.as_ref(), tuples, depth)
            }
            RelExpr::Let { name, value, body } => {
                let value = self.bind_rel(value, depth)?;
                let heading = value.heading.clone();
                self.withs.push((name.clone(), heading));
                let body = self.bind_rel(body, depth);
                self.withs.pop();
                let body = body?;
                Ok(finished(
                    body.heading.clone(),
                    BoundKind::Let {
                        value: Box::new(value),
                        body: Box::new(body),
                    },
                ))
            }
            RelExpr::Project { input, cols } => {
                let input = self.bind_rel(input, depth)?;
                self.bind_project(input, cols)
            }
            RelExpr::Rename { input, map } => {
                let input = self.bind_rel(input, depth)?;
                let heading = rename_heading(&input.heading, map)?;
                Ok(finished(
                    heading,
                    BoundKind::Rename {
                        input: Box::new(input),
                    },
                ))
            }
            RelExpr::Restrict { input, pred } => {
                let input = self.bind_rel(input, depth)?;
                let pred =
                    self.bind_under_row(input.heading.clone(), |ctx| ctx.bind_bool(pred, depth))?;
                Ok(finished(
                    input.heading.clone(),
                    BoundKind::Restrict {
                        input: Box::new(input),
                        pred,
                    },
                ))
            }
            RelExpr::Join(left, right) => {
                let left = self.bind_rel(left, depth)?;
                let right = self.bind_rel(right, depth)?;
                let (heading, on) = join_heading(&left.heading, &right.heading)?;
                Ok(finished(
                    heading,
                    BoundKind::Join {
                        left: Box::new(left),
                        right: Box::new(right),
                        on,
                    },
                ))
            }
            RelExpr::Times(left, right) => {
                let left = self.bind_rel(left, depth)?;
                let right = self.bind_rel(right, depth)?;
                if shared(&left.heading, &right.heading).next().is_some() {
                    return Err(type_err("TIMES shares an attribute name"));
                }
                let heading = concat_heading(&left.heading, &right.heading)?;
                Ok(finished(
                    heading,
                    BoundKind::Times {
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                ))
            }
            RelExpr::Union(left, right) => self.bind_set(left, right, SetKind::Union, depth),
            RelExpr::Minus(left, right) => self.bind_set(left, right, SetKind::Minus, depth),
            RelExpr::Intersect(left, right) => {
                self.bind_set(left, right, SetKind::Intersect, depth)
            }
            RelExpr::Matching(left, right) => self.bind_semi(left, right, false, depth),
            RelExpr::NotMatching(left, right) => self.bind_semi(left, right, true, depth),
            RelExpr::Extend { input, items } => {
                let input = self.bind_rel(input, depth)?;
                let heading_in = input.heading.clone();
                let (scalars, extra) = self.bind_under_row(heading_in.clone(), |ctx| {
                    let mut scalars = Vec::with_capacity(items.len());
                    let mut extra = Vec::with_capacity(items.len());
                    let mut seen = BTreeSet::new();
                    for (name, expr) in items {
                        if heading_in.get(name).is_some() || !seen.insert(name.clone()) {
                            return Err(type_err(format!("extend name `{name}` already exists")));
                        }
                        let (scalar, ty) = ctx.bind_scalar(expr, depth)?;
                        extra.push((name.clone(), ty));
                        scalars.push(scalar);
                    }
                    Ok((scalars, extra))
                })?;
                let mut attrs = heading_attrs(&heading_in);
                attrs.extend(extra);
                Ok(finished(
                    Heading::try_new(attrs)?,
                    BoundKind::Extend {
                        input: Box::new(input),
                        items: scalars,
                    },
                ))
            }
            RelExpr::TClose { input, from, to } => {
                let input = self.bind_rel(input, depth)?;
                if input.heading.len() != 2 {
                    return Err(type_err("TCLOSE needs exactly two attributes"));
                }
                if from == to {
                    return Err(type_err("TCLOSE attributes must differ"));
                }
                let from_attr = input.heading.get(from).ok_or_else(|| {
                    type_err(format!("TCLOSE attribute `{from}` is not in the heading"))
                })?;
                let to_attr = input.heading.get(to).ok_or_else(|| {
                    type_err(format!("TCLOSE attribute `{to}` is not in the heading"))
                })?;
                if from_attr.ty != to_attr.ty {
                    return Err(type_err("TCLOSE attributes have different types"));
                }
                let from_ord = from_attr.ordinal;
                let to_ord = to_attr.ordinal;
                Ok(finished(
                    input.heading.clone(),
                    BoundKind::TClose {
                        input: Box::new(input),
                        from: from_ord,
                        to: to_ord,
                    },
                ))
            }
            RelExpr::Summarize { input, by, aggs } => {
                let input = self.bind_rel(input, depth)?;
                let (heading, group, bound_aggs) =
                    self.bind_summarize(&input.heading, by, aggs, depth)?;
                Ok(finished(
                    heading,
                    BoundKind::Summarize {
                        input: Box::new(input),
                        group,
                        aggs: bound_aggs,
                    },
                ))
            }
            RelExpr::Group {
                input,
                cols,
                as_name,
            } => {
                let input = self.bind_rel(input, depth)?;
                let (heading, packed) = pack_heading(&input.heading, cols, as_name, true)?;
                Ok(finished(
                    heading,
                    BoundKind::Group {
                        input: Box::new(input),
                        cols: packed,
                    },
                ))
            }
            RelExpr::Ungroup { input, attr } => {
                let input = self.bind_rel(input, depth)?;
                let (heading, ordinal) = unpack_heading(&input.heading, attr, true)?;
                Ok(finished(
                    heading,
                    BoundKind::Ungroup {
                        input: Box::new(input),
                        attr: ordinal,
                    },
                ))
            }
            RelExpr::Wrap {
                input,
                cols,
                as_name,
            } => {
                let input = self.bind_rel(input, depth)?;
                let (heading, packed) = pack_heading(&input.heading, cols, as_name, false)?;
                Ok(finished(
                    heading,
                    BoundKind::Wrap {
                        input: Box::new(input),
                        cols: packed,
                    },
                ))
            }
            RelExpr::Unwrap { input, attr } => {
                let input = self.bind_rel(input, depth)?;
                let (heading, ordinal) = unpack_heading(&input.heading, attr, false)?;
                Ok(finished(
                    heading,
                    BoundKind::Unwrap {
                        input: Box::new(input),
                        attr: ordinal,
                    },
                ))
            }
            RelExpr::Top {
                input,
                from,
                to,
                by,
                ord: ord_name,
            } => {
                let input = self.bind_rel(input, depth)?;
                let from = self.bind_top_bound(from, depth)?;
                let to = self.bind_top_bound(to, depth)?;
                let mut seen = BTreeSet::new();
                let mut by_ords = Vec::with_capacity(by.len());
                for name in by {
                    let Some(attr) = input.heading.get(name) else {
                        return Err(type_err(format!("unknown attribute `{name}`")));
                    };
                    if !seen.insert(name.clone()) {
                        return Err(type_err(format!("duplicate attribute `{name}`")));
                    }
                    by_ords.push(attr.ordinal);
                }
                if !orders_relation(&input.heading, &input.keys, &by_ords) {
                    let list = by
                        .iter()
                        .map(|name| name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(type_err(format!(
                        "TOP BY {{ {list} }} does not order the relation"
                    )));
                }
                let mut attrs = heading_attrs(&input.heading);
                let ord_slot = if let Some(name) = ord_name {
                    if input.heading.get(name).is_some() {
                        return Err(type_err(format!("attribute `{name}` already exists")));
                    }
                    let slot = ord(attrs.len())?;
                    attrs.push((name.clone(), builtin("Int")));
                    Some(slot)
                } else {
                    None
                };
                Ok(finished(
                    Heading::try_new(attrs)?,
                    BoundKind::Top {
                        input: Box::new(input),
                        from,
                        to,
                        by: by_ords,
                        ord: ord_slot,
                    },
                ))
            }
        }
    }

    /// Bounds see neither the input nor an outer tuple. A bare parameter learns `INT`.
    fn bind_top_bound(&mut self, expr: &ScalarExpr, depth: u32) -> Result<BoundScalar> {
        let saved_heading = self.heading.take();
        let saved_binders = std::mem::take(&mut self.binders);
        let saved_outers = std::mem::take(&mut self.outers);
        let result = (|| {
            if self.inferred.is_some()
                && let Some(index) = self.bare_slot(expr)?
            {
                self.learn(index, &builtin("Int"))?;
            }
            let (scalar, ty) = self.bind_scalar(expr, depth)?;
            if ty != builtin("Int") {
                return Err(type_err("TOP bound must be an integer"));
            }
            Ok(scalar)
        })();
        self.heading = saved_heading;
        self.binders = saved_binders;
        self.outers = saved_outers;
        result
    }

    fn bind_var(&mut self, name: &Ident, depth: u32) -> Result<Bound> {
        if let Some(index) = self.withs.iter().rposition(|(bound, _)| bound == name) {
            let heading = self.withs[index].1.clone();
            return Ok(finished(heading, BoundKind::WithRef { slot: ord(index)? }));
        }
        let stored = self
            .rels
            .get(name)
            .cloned()
            .ok_or_else(|| type_err(format!("unknown relation `{name}`")))?;
        match stored.kind {
            RelKind::Base | RelKind::System => {
                let mut bound = finished(stored.heading, BoundKind::Get { rel: stored.id });
                bound.keys = Some(super::keys::declared(&stored.keys));
                Ok(bound)
            }
            RelKind::View => {
                let Some(body) = stored.view else {
                    return Err(internal("view body"));
                };
                if self.views.iter().any(|seen| seen == name) {
                    return Err(type_err(format!("recursive view `{name}`")));
                }
                if self.views.len() >= usize::try_from(MAX_VIEW_INLINE).unwrap_or(usize::MAX) {
                    return Err(Error::new(
                        ErrorKind::Limits(LimitKind::PlanNodes),
                        "view is nested too deeply",
                    ));
                }
                self.views.push(name.clone());
                let bound = self.bind_rel(&body, depth);
                self.views.pop();
                let bound = bound?;
                if bound.heading != stored.heading {
                    return Err(type_err(format!(
                        "view `{name}` heading does not match its definition"
                    )));
                }
                Ok(bound)
            }
        }
    }

    fn bind_rel_call(&mut self, name: &Ident, args: &[ScalarExpr], depth: u32) -> Result<Bound> {
        if self.rels.contains_key(name) {
            return Err(type_err(format!(
                "operator `{name}` clashes with a relation"
            )));
        }
        if clashes_with_type(self.types, name) {
            return Err(type_err(format!("operator `{name}` clashes with a type")));
        }
        match self.inline_operator(name, args, depth)? {
            Inlined::Rel(bound) => Ok(bound),
            _ => Err(type_err(format!(
                "operator `{name}` does not return a relation"
            ))),
        }
    }

    fn inline_operator(
        &mut self,
        name: &Ident,
        args: &[ScalarExpr],
        depth: u32,
    ) -> Result<Inlined> {
        if self.op_stack.iter().any(|seen| seen == name) {
            return Err(type_err(format!("recursive operator `{name}`")));
        }
        if self.op_stack.len() >= usize::try_from(MAX_VIEW_INLINE).unwrap_or(usize::MAX) {
            return Err(Error::new(
                ErrorKind::Limits(LimitKind::PlanNodes),
                "operator is nested too deeply",
            ));
        }
        let Some(op) = self.operators.get(name).cloned() else {
            return Err(type_err(format!("unknown operator `{name}`")));
        };
        if args.len() != op.params.len() {
            return Err(type_err(format!(
                "operator `{name}` expects {} arguments",
                op.params.len()
            )));
        }
        let mut bound_args = Vec::with_capacity(args.len());
        for (arg, (param, declared)) in args.iter().zip(&op.params) {
            let (scalar, ty) = self.bind_scalar(arg, depth)?;
            if &ty != declared {
                return Err(type_err(format!(
                    "operator `{name}` argument `{param}` has the wrong type"
                )));
            }
            bound_args.push((param.clone(), scalar, declared.clone()));
        }
        self.op_stack.push(name.clone());
        let saved = std::mem::replace(&mut self.op_params, bound_args);
        let result = self.bind_operator_body(&op, name, depth);
        self.op_params = saved;
        self.op_stack.pop();
        result
    }

    fn bind_operator_body(&mut self, op: &Operator, name: &Ident, depth: u32) -> Result<Inlined> {
        match &op.body {
            OperatorBody::Scalar(expr) => {
                let (scalar, ty) = self.bind_scalar(expr, depth)?;
                let OperatorReturn::Scalar(expected) = &op.returns else {
                    return Err(internal("operator return"));
                };
                if &ty != expected {
                    return Err(type_err(format!(
                        "operator `{name}` returns `{}`",
                        type_label(expected)
                    )));
                }
                Ok(Inlined::Scalar(scalar, ty))
            }
            OperatorBody::Bool(expr) => Ok(Inlined::Bool(self.bind_bool(expr, depth)?)),
            OperatorBody::Rel(expr) => {
                let bound = self.bind_rel(expr, depth)?;
                let OperatorReturn::Relation(heading) = &op.returns else {
                    return Err(internal("operator return"));
                };
                if &bound.heading != heading {
                    return Err(type_err(format!(
                        "operator `{name}` heading does not match its definition"
                    )));
                }
                Ok(Inlined::Rel(bound))
            }
        }
    }

    fn finish_scalar_inline(&self, inlined: Inlined) -> Result<(BoundScalar, TypeRef)> {
        match inlined {
            Inlined::Scalar(scalar, ty) => Ok((scalar, ty)),
            Inlined::Bool(pred) => Ok((bool_as_scalar(pred), builtin("Bool"))),
            Inlined::Rel(bound) => {
                let ty = TypeRef::Relation(bound.heading.clone());
                Ok((BoundScalar::Rel(Box::new(bound)), ty))
            }
        }
    }

    fn bind_value_pred(&mut self, scalar: &ScalarExpr, depth: u32) -> Result<BoundBool> {
        let call = match scalar {
            ScalarExpr::Selector { ty, arg } if self.operators.contains_key(ty) => {
                Some((ty.clone(), vec![arg.as_ref().clone()]))
            }
            ScalarExpr::Apply { name, args } if self.operators.contains_key(name) => {
                Some((name.clone(), args.clone()))
            }
            _ => None,
        };
        if let Some((name, args)) = call {
            if clashes_with_type(self.types, &name) {
                return Err(type_err(format!("operator `{name}` clashes with a type")));
            }
            return match self.inline_operator(&name, &args, depth)? {
                Inlined::Bool(pred) => Ok(pred),
                _ => Err(type_err("predicate must be boolean")),
            };
        }
        let (bound, ty) = self.bind_scalar(scalar, depth)?;
        if ty != builtin("Bool") {
            return Err(type_err("predicate must be boolean"));
        }
        Ok(BoundBool::Cmp(
            bound,
            crate::ast::CmpOp::Eq,
            BoundScalar::Lit(Value::Bool(true)),
        ))
    }

    fn bind_set(
        &mut self,
        left: &RelExpr,
        right: &RelExpr,
        kind: SetKind,
        depth: u32,
    ) -> Result<Bound> {
        let left = self.bind_rel(left, depth)?;
        let right = self.bind_rel(right, depth)?;
        if left.heading != right.heading {
            return Err(type_err("set operands have different headings"));
        }
        let heading = left.heading.clone();
        let kind = match kind {
            SetKind::Union => BoundKind::Union(Box::new(left), Box::new(right)),
            SetKind::Minus => BoundKind::Minus(Box::new(left), Box::new(right)),
            SetKind::Intersect => BoundKind::Intersect(Box::new(left), Box::new(right)),
        };
        Ok(finished(heading, kind))
    }

    fn bind_semi(
        &mut self,
        left: &RelExpr,
        right: &RelExpr,
        anti: bool,
        depth: u32,
    ) -> Result<Bound> {
        let left = self.bind_rel(left, depth)?;
        let right = self.bind_rel(right, depth)?;
        let on = join_pairs(&left.heading, &right.heading)?;
        let heading = left.heading.clone();
        let kind = if anti {
            BoundKind::NotMatching {
                left: Box::new(left),
                right: Box::new(right),
                on,
            }
        } else {
            BoundKind::Matching {
                left: Box::new(left),
                right: Box::new(right),
                on,
            }
        };
        Ok(finished(heading, kind))
    }

    fn bind_literal(
        &mut self,
        heading: Option<&Heading>,
        tuples: &[TupleLit],
        depth: u32,
    ) -> Result<Bound> {
        if let Some(heading) = heading {
            self.types.intern_heading(heading)?;
            let mut rows = Vec::with_capacity(tuples.len());
            for tuple in tuples {
                rows.push(self.bind_tuple(heading, tuple, depth)?);
            }
            return Ok(finished(heading.clone(), BoundKind::Literal { rows }));
        }
        let Some(first) = tuples.first() else {
            return Err(type_err("an inferred relation literal needs a tuple"));
        };
        if first.fields.is_empty() {
            return Err(type_err("an inferred tuple needs a field"));
        }
        let mut names = Vec::new();
        let mut attrs = Vec::new();
        let mut seen = BTreeSet::new();
        let mut first_row = Vec::new();
        for (name, expr) in &first.fields {
            if !seen.insert(name.clone()) {
                return Err(type_err(format!("duplicate attribute `{name}`")));
            }
            let (scalar, ty) = self.bind_scalar(expr, depth)?;
            names.push(name.clone());
            attrs.push((name.clone(), ty));
            first_row.push(scalar);
        }
        let heading = Heading::try_new(attrs)?;
        let mut rows = vec![first_row];
        for tuple in tuples.iter().skip(1) {
            if tuple.fields.len() != names.len()
                || tuple
                    .fields
                    .iter()
                    .zip(&names)
                    .any(|((name, _), expected)| name != expected)
            {
                return Err(type_err("tuple does not match the inferred heading"));
            }
            rows.push(self.bind_tuple(&heading, tuple, depth)?);
        }
        Ok(finished(heading, BoundKind::Literal { rows }))
    }

    fn bind_tuple(
        &mut self,
        heading: &Heading,
        tuple: &TupleLit,
        depth: u32,
    ) -> Result<Vec<BoundScalar>> {
        let mut provided: BTreeMap<Ident, BoundScalar> = BTreeMap::new();
        for (name, expr) in &tuple.fields {
            if provided.contains_key(name) {
                return Err(type_err(format!("duplicate attribute `{name}`")));
            }
            let Some(attr) = heading.get(name) else {
                return Err(type_err(format!("unknown attribute `{name}`")));
            };
            if self.inferred.is_some()
                && let Some(index) = self.bare_slot(expr)?
            {
                self.learn(index, &attr.ty)?;
            }
            let (scalar, ty) = self.bind_scalar(expr, depth)?;
            if ty != attr.ty {
                return Err(type_err(format!("attribute `{name}` has the wrong type")));
            }
            provided.insert(name.clone(), scalar);
        }
        if provided.len() != heading.len() {
            return Err(type_err("tuple is missing an attribute"));
        }
        let mut row = Vec::with_capacity(heading.len());
        for attr in heading.attrs() {
            let Some(scalar) = provided.remove(&attr.name) else {
                return Err(internal("tuple field"));
            };
            row.push(scalar);
        }
        Ok(row)
    }

    fn bind_project(&mut self, input: Bound, cols: &ProjectList) -> Result<Bound> {
        let (keep, attrs) = match cols {
            ProjectList::Only(names) => {
                let mut seen = BTreeSet::new();
                let mut keep = Vec::new();
                let mut attrs = Vec::new();
                for name in names {
                    if !seen.insert(name.clone()) {
                        return Err(type_err(format!("duplicate attribute `{name}`")));
                    }
                    let attr = input
                        .heading
                        .get(name)
                        .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))?;
                    keep.push(attr.ordinal);
                    attrs.push((name.clone(), attr.ty.clone()));
                }
                (keep, attrs)
            }
            ProjectList::AllBut(names) => {
                let mut dropped = BTreeSet::new();
                for name in names {
                    if input.heading.get(name).is_none() {
                        return Err(type_err(format!("unknown attribute `{name}`")));
                    }
                    if !dropped.insert(name.clone()) {
                        return Err(type_err(format!("duplicate attribute `{name}`")));
                    }
                }
                let mut keep = Vec::new();
                let mut attrs = Vec::new();
                for attr in input.heading.attrs() {
                    if dropped.contains(&attr.name) {
                        continue;
                    }
                    keep.push(attr.ordinal);
                    attrs.push((attr.name.clone(), attr.ty.clone()));
                }
                (keep, attrs)
            }
        };
        Ok(finished(
            Heading::try_new(attrs)?,
            BoundKind::Project {
                input: Box::new(input),
                keep,
            },
        ))
    }

    fn bind_summarize(
        &mut self,
        input: &Heading,
        by: &[Ident],
        aggs: &[AggItem],
        depth: u32,
    ) -> Result<(Heading, Vec<u16>, Vec<BoundAgg>)> {
        let mut seen = BTreeSet::new();
        let mut group = Vec::new();
        let mut attrs = Vec::new();
        for name in by {
            let attr = input
                .get(name)
                .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))?;
            if !seen.insert(name.clone()) {
                return Err(type_err(format!("duplicate summary attribute `{name}`")));
            }
            group.push(attr.ordinal);
            attrs.push((name.clone(), attr.ty.clone()));
        }
        let bound_aggs = self.bind_under_row(input.clone(), |ctx| {
            let mut bound_aggs = Vec::with_capacity(aggs.len());
            for agg in aggs {
                if !seen.insert(agg.name.clone()) {
                    return Err(type_err(format!(
                        "duplicate summary attribute `{}`",
                        agg.name
                    )));
                }
                let (bound, ty) = ctx.bind_agg(agg, depth)?;
                attrs.push((agg.name.clone(), ty));
                bound_aggs.push(bound);
            }
            Ok(bound_aggs)
        })?;
        Ok((Heading::try_new(attrs)?, group, bound_aggs))
    }

    fn bind_agg(&mut self, agg: &AggItem, depth: u32) -> Result<(BoundAgg, TypeRef)> {
        match agg.func {
            AggFunc::Count => {
                if agg.arg.is_some() {
                    return Err(type_err("COUNT takes no argument"));
                }
                Ok((
                    BoundAgg {
                        func: AggFunc::Count,
                        arg: None,
                    },
                    builtin("Int"),
                ))
            }
            AggFunc::Sum | AggFunc::Min | AggFunc::Max => {
                let (scalar, ty) = self.bind_scalar(agg_arg(agg)?, depth)?;
                if !is_numeric(&ty) {
                    return Err(type_err("SUM, MIN, and MAX need Int or Dec"));
                }
                Ok((
                    BoundAgg {
                        func: agg.func,
                        arg: Some(scalar),
                    },
                    ty,
                ))
            }
            AggFunc::And | AggFunc::Or => {
                let (scalar, ty) = self.bind_scalar(agg_arg(agg)?, depth)?;
                if ty != builtin("Bool") {
                    return Err(type_err("AND and OR need Bool"));
                }
                Ok((
                    BoundAgg {
                        func: agg.func,
                        arg: Some(scalar),
                    },
                    ty,
                ))
            }
        }
    }

    fn bind_write(&mut self, write: &Write, depth: u32) -> Result<Bound> {
        let depth = deepen(depth)?;
        let name = write_target(write);
        if name.as_str().starts_with("sys.") {
            return Err(type_err(format!("cannot assign to `{name}`")));
        }
        let stored = self
            .rels
            .get(name)
            .cloned()
            .ok_or_else(|| type_err(format!("unknown relation `{name}`")))?;
        if stored.kind != RelKind::Base {
            return Err(type_err(format!("cannot assign to `{name}`")));
        }
        match write {
            Write::Assign { expr, .. } => {
                let input = self.bind_rel(expr, depth)?;
                if input.heading != stored.heading {
                    return Err(type_err(format!(
                        "assignment heading does not match `{name}`"
                    )));
                }
                Ok(finished(
                    stored.heading,
                    BoundKind::Assign {
                        rel: stored.id,
                        input: Box::new(input),
                    },
                ))
            }
            Write::Insert { expr, .. } => {
                let input = self.bind_rel(expr, depth)?;
                if input.heading != stored.heading {
                    return Err(type_err(format!(
                        "assignment heading does not match `{name}`"
                    )));
                }
                Ok(finished(
                    stored.heading,
                    BoundKind::Insert {
                        rel: stored.id,
                        input: Box::new(input),
                    },
                ))
            }
            Write::Delete { pred, .. } => {
                let pred = match pred {
                    None => BoundBool::Lit(true),
                    Some(pred) => self
                        .bind_under_row(stored.heading.clone(), |ctx| ctx.bind_bool(pred, depth))?,
                };
                Ok(finished(
                    stored.heading,
                    BoundKind::Delete {
                        rel: stored.id,
                        pred,
                    },
                ))
            }
            Write::Update { pred, sets, .. } => {
                let pred = match pred {
                    None => BoundBool::Lit(true),
                    Some(pred) => self
                        .bind_under_row(stored.heading.clone(), |ctx| ctx.bind_bool(pred, depth))?,
                };
                let mut seen = BTreeSet::new();
                let bound_sets = self.bind_under_row(stored.heading.clone(), |ctx| {
                    let mut bound_sets = Vec::with_capacity(sets.len());
                    for (attr_name, expr) in sets {
                        if !seen.insert(attr_name.clone()) {
                            return Err(type_err(format!("duplicate update of `{attr_name}`")));
                        }
                        let Some(attr) = stored.heading.get(attr_name) else {
                            return Err(type_err(format!("unknown attribute `{attr_name}`")));
                        };
                        if ctx.inferred.is_some()
                            && let Some(index) = ctx.bare_slot(expr)?
                        {
                            ctx.learn(index, &attr.ty)?;
                        }
                        let (scalar, ty) = ctx.bind_scalar(expr, depth)?;
                        if ty != attr.ty {
                            return Err(type_err(format!(
                                "attribute `{attr_name}` has the wrong type"
                            )));
                        }
                        bound_sets.push((attr.ordinal, scalar));
                    }
                    Ok(bound_sets)
                })?;
                Ok(finished(
                    stored.heading,
                    BoundKind::Update {
                        rel: stored.id,
                        pred,
                        sets: bound_sets,
                    },
                ))
            }
        }
    }

    fn bind_under_row<T>(
        &mut self,
        heading: Heading,
        body: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let saved_heading = self.heading.replace(heading);
        let saved_binders = std::mem::take(&mut self.binders);
        let result = body(self);
        self.heading = saved_heading;
        self.binders = saved_binders;
        result
    }

    fn bind_nested_rel(&mut self, expr: &RelExpr, depth: u32) -> Result<Bound> {
        let saved_heading = self.heading.clone();
        let saved_binders = self.binders.clone();
        self.outers.push(Outer {
            heading: saved_heading.clone(),
            binders: saved_binders.iter().map(|(name, _)| name.clone()).collect(),
        });
        self.heading = None;
        self.binders.clear();
        let result = self.bind_rel(expr, depth);
        self.outers.pop();
        self.heading = saved_heading;
        self.binders = saved_binders;
        result
    }

    fn current_heading(&self) -> Result<Heading> {
        if let Some(heading) = &self.heading {
            return Ok(heading.clone());
        }
        for outer in self.outers.iter().rev() {
            if let Some(heading) = &outer.heading {
                return Ok(heading.clone());
            }
        }
        Err(type_err("TUPLE needs a current tuple"))
    }

    fn bind_scalar(&mut self, expr: &ScalarExpr, depth: u32) -> Result<(BoundScalar, TypeRef)> {
        let depth = deepen(depth)?;
        match expr {
            ScalarExpr::Attr { qualifier, name } => {
                if qualifier.is_some() {
                    return Err(unsupported("qualified attribute"));
                }
                if let Some((_, scalar, ty)) = self
                    .op_params
                    .iter()
                    .rev()
                    .find(|(param, _, _)| param == name)
                {
                    return Ok((scalar.clone(), ty.clone()));
                }
                let (attr, ty) = self.resolve_attr(name)?;
                Ok((BoundScalar::Attr(attr), ty))
            }
            ScalarExpr::Lit(lit) => {
                let (value, ty) = lit_value(lit)?;
                Ok((BoundScalar::Lit(value), ty))
            }
            ScalarExpr::ParamPos(index) => {
                let ty = self.param_ty(*index)?;
                Ok((BoundScalar::Param(*index), ty))
            }
            ScalarExpr::ParamNamed(name) => {
                let index = self.named_slot(name)?;
                let ty = self.param_ty(index)?;
                Ok((BoundScalar::Param(index), ty))
            }
            ScalarExpr::Selector { ty, arg } => {
                if self.operators.contains_key(ty) {
                    if clashes_with_type(self.types, ty) {
                        return Err(type_err(format!("operator `{ty}` clashes with a type")));
                    }
                    let one = [arg.as_ref().clone()];
                    let inlined = self.inline_operator(ty, &one, depth)?;
                    return self.finish_scalar_inline(inlined);
                }
                let decl = self.types.possrep(ty)?;
                if self.inferred.is_some()
                    && let Some(index) = self.bare_slot(arg)?
                {
                    self.learn(index, &decl.rep)?;
                }
                let (arg, arg_ty) = self.bind_scalar(arg, depth)?;
                if arg_ty != decl.rep {
                    return Err(type_err(format!(
                        "selector `{ty}` expects its representation"
                    )));
                }
                Ok((
                    BoundScalar::Selector {
                        type_id: decl.type_id,
                        arg: Box::new(arg),
                    },
                    TypeRef::named(ty.clone()),
                ))
            }
            ScalarExpr::Apply { name, args } => {
                if self.operators.contains_key(name) && clashes_with_type(self.types, name) {
                    return Err(type_err(format!("operator `{name}` clashes with a type")));
                }
                let inlined = self.inline_operator(name, args, depth)?;
                self.finish_scalar_inline(inlined)
            }
            ScalarExpr::The(arg) => {
                let (arg, arg_ty) = self.bind_scalar(arg, depth)?;
                let TypeRef::Named { name, args } = &arg_ty else {
                    return Err(type_err("THE expects a possrep"));
                };
                if !args.is_empty() {
                    return Err(type_err("THE expects a possrep"));
                }
                let decl = self.types.possrep(name)?;
                Ok((BoundScalar::The(Box::new(arg)), decl.rep))
            }
            ScalarExpr::Cast { expr, ty } => {
                if self.inferred.is_some()
                    && let Some(index) = self.bare_slot(expr)?
                {
                    self.learn(index, ty)?;
                }
                let (arg, source) = self.bind_scalar(expr, depth)?;
                if !castable(self.types, &source, ty) {
                    return Err(type_err("cast is not exact"));
                }
                Ok((
                    BoundScalar::Cast {
                        ty: ty.clone(),
                        arg: Box::new(arg),
                    },
                    ty.clone(),
                ))
            }
            ScalarExpr::Unary { op, expr } => {
                let UnaryOp::Neg = op;
                let (arg, ty) = self.bind_scalar(expr, depth)?;
                if !is_numeric(&ty) {
                    return Err(type_err("unary minus expects Int or Dec"));
                }
                Ok((BoundScalar::Unary(*op, Box::new(arg)), ty))
            }
            ScalarExpr::Binary { op, left, right } => {
                let (left_s, left_ty) = self.bind_scalar(left, depth)?;
                let (right_s, right_ty) = self.bind_scalar(right, depth)?;
                let ty = binary_ty(*op, &left_ty, &right_ty)?;
                Ok((
                    BoundScalar::Binary(*op, Box::new(left_s), Box::new(right_s)),
                    ty,
                ))
            }
            ScalarExpr::If { cond, then_, else_ } => {
                let cond = self.bind_bool(cond, depth)?;
                let (then_s, then_ty) = self.bind_scalar(then_, depth)?;
                let (else_s, else_ty) = self.bind_scalar(else_, depth)?;
                if then_ty != else_ty {
                    return Err(type_err("IF branches have different types"));
                }
                Ok((
                    BoundScalar::If(Box::new(cond), Box::new(then_s), Box::new(else_s)),
                    then_ty,
                ))
            }
            ScalarExpr::Construct {
                ty,
                args,
                variant,
                fields,
            } => self.bind_construct(ty, args, variant, fields, depth),
            ScalarExpr::Case { scrutinee, arms } => {
                let (scrutinee, ty) = self.bind_scalar(scrutinee, depth)?;
                let (bound_arms, result) = self.bind_arms(&ty, arms, true, depth)?;
                Ok((
                    BoundScalar::Case {
                        scrutinee: Box::new(scrutinee),
                        arms: bound_arms,
                    },
                    result,
                ))
            }
            ScalarExpr::Tuple(fields) => self.bind_tuple_scalar(fields, depth),
            ScalarExpr::Rel(expr) => {
                let bound = self.bind_nested_rel(expr, depth)?;
                let ty = TypeRef::Relation(bound.heading.clone());
                Ok((BoundScalar::Rel(Box::new(bound)), ty))
            }
        }
    }

    fn bind_tuple_scalar(
        &mut self,
        fields: &[(Ident, ScalarExpr)],
        depth: u32,
    ) -> Result<(BoundScalar, TypeRef)> {
        if fields.is_empty() {
            let heading = Heading::empty();
            return Ok((
                BoundScalar::Tuple {
                    heading: heading.clone(),
                    fields: Vec::new(),
                },
                TypeRef::Tuple(heading),
            ));
        }
        let mut seen = BTreeSet::new();
        let mut attrs = Vec::with_capacity(fields.len());
        let mut bound_fields = Vec::with_capacity(fields.len());
        for (name, expr) in fields {
            if !seen.insert(name.clone()) {
                return Err(type_err(format!("duplicate attribute `{name}`")));
            }
            let (scalar, ty) = self.bind_scalar(expr, depth)?;
            attrs.push((name.clone(), ty));
            bound_fields.push(scalar);
        }
        let heading = Heading::try_new(attrs)?;
        self.types.intern_heading(&heading)?;
        Ok((
            BoundScalar::Tuple {
                heading: heading.clone(),
                fields: bound_fields,
            },
            TypeRef::Tuple(heading),
        ))
    }

    fn bind_bool(&mut self, expr: &BoolExpr, depth: u32) -> Result<BoundBool> {
        let depth = deepen(depth)?;
        match expr {
            BoolExpr::Lit(value) => Ok(BoundBool::Lit(*value)),
            BoolExpr::Value(scalar) => self.bind_value_pred(scalar, depth),
            BoolExpr::Not(inner) => Ok(BoundBool::Not(Box::new(self.bind_bool(inner, depth)?))),
            BoolExpr::And(left, right) => Ok(BoundBool::And(
                Box::new(self.bind_bool(left, depth)?),
                Box::new(self.bind_bool(right, depth)?),
            )),
            BoolExpr::Or(left, right) => Ok(BoundBool::Or(
                Box::new(self.bind_bool(left, depth)?),
                Box::new(self.bind_bool(right, depth)?),
            )),
            BoolExpr::Cmp(left, op, right) => self.bind_cmp(left, *op, right, depth),
            BoolExpr::StartsWith(left, right) => {
                let (left, left_ty) = self.bind_scalar(left, depth)?;
                let (right, right_ty) = self.bind_scalar(right, depth)?;
                let text = builtin("Text");
                let bytes = builtin("Bytes");
                if !((left_ty == text && right_ty == text)
                    || (left_ty == bytes && right_ty == bytes))
                {
                    return Err(type_err("STARTS_WITH expects Text or Bytes"));
                }
                Ok(BoundBool::StartsWith(left, right))
            }
            BoolExpr::RelCmp(_, _, _) | BoolExpr::Exists(_) if self.local => {
                Err(type_err("a type constraint cannot reference a relation"))
            }
            BoolExpr::RelCmp(left, op, right) => {
                let left = self.bind_nested_rel(left, depth)?;
                let right = self.bind_nested_rel(right, depth)?;
                if left.heading != right.heading {
                    return Err(type_err(
                        "relation comparison operands have different headings",
                    ));
                }
                Ok(BoundBool::RelCmp(Box::new(left), *op, Box::new(right)))
            }
            BoolExpr::Exists(inner) => {
                let inner = self.bind_nested_rel(inner, depth)?;
                Ok(BoundBool::Exists(Box::new(inner)))
            }
            BoolExpr::Is {
                scrutinee,
                ty,
                args,
                variant,
            } => {
                let (scrutinee, actual) = self.bind_scalar(scrutinee, depth)?;
                let (type_id, variant_ord) = self.resolve_is(&actual, ty, args, variant)?;
                Ok(BoundBool::Is {
                    scrutinee,
                    type_id,
                    variant_ord,
                })
            }
            BoolExpr::Case { scrutinee, arms } => {
                let (scrutinee, ty) = self.bind_scalar(scrutinee, depth)?;
                let (bound_arms, _) = self.bind_arms(&ty, arms, false, depth)?;
                Ok(BoundBool::Case {
                    scrutinee,
                    arms: bound_arms,
                })
            }
        }
    }

    fn bind_construct(
        &mut self,
        name: &Ident,
        args: &[TypeRef],
        variant: &Ident,
        fields: &[(Ident, ScalarExpr)],
        depth: u32,
    ) -> Result<(BoundScalar, TypeRef)> {
        let inst = self.types.lookup_sum(name, args)?;
        let Some((index, spec)) = inst
            .variants
            .iter()
            .enumerate()
            .find(|(_, item)| &item.name == variant)
        else {
            return Err(type_err(format!("unknown variant `{name}::{variant}`")));
        };
        let spec = spec.clone();
        let mut provided = BTreeMap::new();
        for (field, expr) in fields {
            if provided.contains_key(field) {
                return Err(type_err(format!("duplicate field `{field}`")));
            }
            let Some((_, expected)) = spec.fields.iter().find(|(item, _)| item == field) else {
                return Err(type_err(format!("unknown field `{field}`")));
            };
            if self.inferred.is_some()
                && let Some(index) = self.bare_slot(expr)?
            {
                self.learn(index, expected)?;
            }
            let (scalar, got) = self.bind_scalar(expr, depth)?;
            if &got != expected {
                return Err(type_err(format!("field `{field}` has the wrong type")));
            }
            provided.insert(field.clone(), scalar);
        }
        if provided.len() != spec.fields.len() {
            return Err(type_err(format!("missing field on `{name}::{variant}`")));
        }
        let mut ordered = Vec::with_capacity(spec.fields.len());
        for (field, _) in &spec.fields {
            let Some(scalar) = provided.remove(field) else {
                return Err(internal("construct field"));
            };
            ordered.push(scalar);
        }
        let variant_ord = u32::try_from(index).map_err(|_| internal("variant ordinal"))?;
        Ok((
            BoundScalar::Construct {
                type_id: inst.type_id,
                variant_ord,
                fields: ordered,
            },
            applied(name.clone(), args),
        ))
    }

    fn resolve_is(
        &mut self,
        actual: &TypeRef,
        ty: &Ident,
        args: &[TypeRef],
        variant: &Ident,
    ) -> Result<(u32, u32)> {
        let TypeRef::Named {
            name,
            args: actual_args,
        } = actual
        else {
            return Err(type_err("IS expects a sum"));
        };
        if !matches!(self.types.decls.get(name), Some(Decl::Sum(_))) || name != ty {
            return Err(type_err("IS expects a sum"));
        }
        if !args.is_empty() && args != actual_args.as_slice() {
            return Err(type_err("IS type arguments do not match the scrutinee"));
        }
        let inst = self.types.lookup_sum(name, actual_args)?;
        let Some(index) = inst.variants.iter().position(|item| &item.name == variant) else {
            return Err(type_err(format!("unknown variant `{ty}::{variant}`")));
        };
        let variant_ord = u32::try_from(index).map_err(|_| internal("variant ordinal"))?;
        Ok((inst.type_id, variant_ord))
    }

    fn bind_arms(
        &mut self,
        ty: &TypeRef,
        arms: &[CaseArm],
        scalar: bool,
        depth: u32,
    ) -> Result<(Vec<BoundCaseArm>, TypeRef)> {
        if arms.is_empty() {
            return Err(type_err("CASE needs an arm"));
        }
        self.ensure_matchable(ty)?;
        let variant_total = self.variant_total(ty)?;
        let mut covered = BTreeSet::new();
        let mut total = false;
        let mut result: Option<TypeRef> = None;
        let mut bound_arms = Vec::with_capacity(arms.len());
        for arm in arms {
            let pat = self.bind_pattern(ty, &arm.pattern)?;
            if arm_unreachable(total, &covered, variant_total, &pat.coverage) {
                return Err(type_err("unreachable CASE arm"));
            }
            if arm.guard.is_none() {
                match pat.coverage {
                    Coverage::Total => total = true,
                    Coverage::Variant(ord) => {
                        covered.insert(ord);
                    }
                    Coverage::Partial { .. } => {}
                }
            }
            let saved = self.binders.len();
            self.binders.extend(pat.binders.iter().cloned());
            let guard = match &arm.guard {
                Some(guard) => Some(Box::new(self.bind_bool(guard, depth)?)),
                None => None,
            };
            let arm_ty = match &arm.body {
                CaseBody::Scalar(expr) if scalar => {
                    let (body, arm_ty) = self.bind_scalar(expr, depth)?;
                    bound_arms.push(BoundCaseArm {
                        pattern: pat.pat,
                        guard,
                        body: BoundCaseBody::Scalar(Box::new(body)),
                    });
                    arm_ty
                }
                CaseBody::Bool(expr) if !scalar => {
                    let body = self.bind_bool(expr, depth)?;
                    bound_arms.push(BoundCaseArm {
                        pattern: pat.pat,
                        guard,
                        body: BoundCaseBody::Bool(Box::new(body)),
                    });
                    builtin("Bool")
                }
                CaseBody::Scalar(_) => {
                    self.binders.truncate(saved);
                    return Err(type_err("boolean CASE arm has a scalar body"));
                }
                CaseBody::Bool(_) => {
                    self.binders.truncate(saved);
                    return Err(type_err("scalar CASE arm has a boolean body"));
                }
            };
            self.binders.truncate(saved);
            if let Some(previous) = &result {
                if previous != &arm_ty {
                    return Err(type_err("CASE arms have different types"));
                }
            } else {
                result = Some(arm_ty);
            }
        }
        let exhaustive = total || variant_total.is_some_and(|count| covered.len() == count);
        if !exhaustive {
            return Err(type_err("CASE is not exhaustive"));
        }
        let Some(result) = result else {
            return Err(type_err("CASE needs an arm"));
        };
        Ok((bound_arms, result))
    }

    fn bind_pattern(&mut self, ty: &TypeRef, pat: &Pattern) -> Result<PatBound> {
        let mut binders = Vec::new();
        let (pat, coverage) = self.bind_pat(ty, pat, &mut binders)?;
        Ok(PatBound {
            pat,
            binders,
            coverage,
        })
    }

    fn bind_pat(
        &mut self,
        ty: &TypeRef,
        pat: &Pattern,
        binders: &mut Vec<(Ident, TypeRef)>,
    ) -> Result<(BoundPattern, Coverage)> {
        match pat {
            Pattern::Wild => Ok((BoundPattern::Wild, Coverage::Total)),
            Pattern::Bind(name) => {
                self.claim_binder(binders, name)?;
                let slot = ord(self.binders.len() + binders.len())?;
                binders.push((name.clone(), ty.clone()));
                Ok((BoundPattern::Bind(slot), Coverage::Total))
            }
            Pattern::Variant {
                ty: name,
                args,
                variant,
                fields,
            } => self.bind_variant_pat(ty, name, args, variant, fields, binders),
            Pattern::Tuple(fields) => self.bind_tuple_pat(ty, fields, binders),
        }
    }

    fn bind_variant_pat(
        &mut self,
        ty: &TypeRef,
        name: &Ident,
        args: &[TypeRef],
        variant: &Ident,
        fields: &[FieldPat],
        binders: &mut Vec<(Ident, TypeRef)>,
    ) -> Result<(BoundPattern, Coverage)> {
        let TypeRef::Named {
            name: actual,
            args: actual_args,
        } = ty
        else {
            return Err(type_err("variant pattern expects a sum"));
        };
        if actual != name {
            return Err(type_err("pattern type does not match the scrutinee"));
        }
        if !args.is_empty() && args != actual_args.as_slice() {
            return Err(type_err(
                "pattern type arguments do not match the scrutinee",
            ));
        }
        let inst = self.types.lookup_sum(actual, actual_args)?;
        let Some(index) = inst.variants.iter().position(|item| &item.name == variant) else {
            return Err(type_err(format!("unknown variant `{name}::{variant}`")));
        };
        let spec = inst.variants[index].clone();
        let variant_ord = u32::try_from(index).map_err(|_| internal("variant ordinal"))?;
        let positions = spec_fields(&spec)?;
        let bound_fields = self.bind_field_list(&positions, fields, binders)?;
        let covers = bound_fields.iter().all(|(_, covers)| *covers);
        let coverage = if covers {
            Coverage::Variant(variant_ord)
        } else {
            Coverage::Partial {
                variant: Some(variant_ord),
            }
        };
        let fields = bound_fields.into_iter().map(|(field, _)| field).collect();
        Ok((
            BoundPattern::Variant {
                variant_ord,
                fields,
            },
            coverage,
        ))
    }

    fn bind_tuple_pat(
        &mut self,
        ty: &TypeRef,
        fields: &[FieldPat],
        binders: &mut Vec<(Ident, TypeRef)>,
    ) -> Result<(BoundPattern, Coverage)> {
        let TypeRef::Tuple(heading) = ty else {
            return Err(type_err("tuple pattern expects a tuple"));
        };
        let listed: Vec<(Ident, TypeRef, u16)> = heading
            .attrs()
            .iter()
            .map(|attr| (attr.name.clone(), attr.ty.clone(), attr.ordinal))
            .collect();
        let bound_fields = self.bind_field_list(&listed, fields, binders)?;
        let covers = bound_fields.iter().all(|(_, covers)| *covers);
        let coverage = if covers {
            Coverage::Total
        } else {
            Coverage::Partial { variant: None }
        };
        Ok((
            BoundPattern::Tuple(bound_fields.into_iter().map(|(field, _)| field).collect()),
            coverage,
        ))
    }

    /// `positions` are the legal fields. Tuple patterns use heading ordinals; variants use field index.
    fn bind_field_list(
        &mut self,
        positions: &[(Ident, TypeRef, u16)],
        fields: &[FieldPat],
        binders: &mut Vec<(Ident, TypeRef)>,
    ) -> Result<Vec<(BoundFieldPat, bool)>> {
        let mut seen = BTreeSet::new();
        let mut bound = Vec::new();
        for field in fields {
            if !seen.insert(field.field.clone()) {
                return Err(type_err(format!("field `{}` is listed twice", field.field)));
            }
            let Some((_, field_ty, ordinal)) =
                positions.iter().find(|(name, _, _)| name == &field.field)
            else {
                return Err(type_err(format!("unknown field `{}`", field.field)));
            };
            let owned;
            let pat = match &field.pat {
                Some(pat) => pat.as_ref(),
                None => {
                    owned = Pattern::Bind(field.field.clone());
                    &owned
                }
            };
            let (pat, coverage) = self.bind_pat(field_ty, pat, binders)?;
            let covers = covers_type(&coverage, field_ty, self.types);
            bound.push((
                BoundFieldPat {
                    ordinal: *ordinal,
                    pat: Box::new(pat),
                },
                covers,
            ));
        }
        Ok(bound)
    }

    fn claim_binder(&self, binders: &[(Ident, TypeRef)], name: &Ident) -> Result<()> {
        let in_row = self
            .heading
            .as_ref()
            .is_some_and(|heading| heading.get(name).is_some());
        if in_row
            || self.binders.iter().any(|(bound, _)| bound == name)
            || binders.iter().any(|(bound, _)| bound == name)
        {
            return Err(type_err(format!("binder `{name}` is already in scope")));
        }
        Ok(())
    }

    fn ensure_matchable(&mut self, ty: &TypeRef) -> Result<()> {
        match ty {
            TypeRef::Tuple(_) => Ok(()),
            TypeRef::Named { name, args } => {
                let kind = match self.types.decls.get(name) {
                    Some(Decl::Sum(_)) => SumKind::Sum,
                    Some(Decl::Possrep(_)) => SumKind::Possrep,
                    None => SumKind::Missing,
                };
                match kind {
                    SumKind::Sum => {
                        self.types.lookup_sum(name, args)?;
                        Ok(())
                    }
                    SumKind::Possrep => Err(type_err("CASE does not match a possrep; use THE")),
                    SumKind::Missing => Err(type_err("CASE scrutinee must be a sum or a tuple")),
                }
            }
            _ => Err(type_err("CASE scrutinee must be a sum or a tuple")),
        }
    }

    fn variant_total(&self, ty: &TypeRef) -> Result<Option<usize>> {
        match ty {
            TypeRef::Tuple(_) => Ok(None),
            TypeRef::Named { .. } => {
                let Some(inst) = self.types.instantiation(ty) else {
                    return Err(type_err("sum type is not instantiated"));
                };
                Ok(Some(inst.variants.len()))
            }
            _ => Err(type_err("CASE scrutinee must be a sum or a tuple")),
        }
    }

    fn resolve_attr(&self, name: &Ident) -> Result<(AttrRef, TypeRef)> {
        if let Some((index, (_, ty))) = self
            .binders
            .iter()
            .enumerate()
            .find(|(_, (bound, _))| bound == name)
        {
            return Ok((
                AttrRef {
                    input: 1,
                    ordinal: ord(index)?,
                },
                ty.clone(),
            ));
        }
        if let Some(heading) = &self.heading
            && let Some(attr) = heading.get(name)
        {
            return Ok((
                AttrRef {
                    input: 0,
                    ordinal: attr.ordinal,
                },
                attr.ty.clone(),
            ));
        }
        for outer in self.outers.iter().rev() {
            let in_binders = outer.binders.iter().any(|bound| bound == name);
            let in_heading = outer
                .heading
                .as_ref()
                .is_some_and(|heading| heading.get(name).is_some());
            if in_binders || in_heading {
                return Err(unsupported("correlation"));
            }
        }
        Err(type_err(format!("unknown attribute `{name}`")))
    }

    fn bind_cmp(
        &mut self,
        left: &ScalarExpr,
        op: crate::ast::CmpOp,
        right: &ScalarExpr,
        depth: u32,
    ) -> Result<BoundBool> {
        if self.inferred.is_some() {
            let left_bare = is_bare_param(left);
            let right_bare = is_bare_param(right);
            if left_bare && !right_bare {
                let left_index = self.bare_slot(left)?;
                let (right_s, right_ty) = self.bind_scalar(right, depth)?;
                if let Some(index) = left_index {
                    self.learn(index, &right_ty)?;
                }
                let (left_s, left_ty) = self.bind_scalar(left, depth)?;
                return cmp_pair(left_s, left_ty, op, right_s, right_ty);
            }
            if right_bare && !left_bare {
                let (left_s, left_ty) = self.bind_scalar(left, depth)?;
                let right_index = self.bare_slot(right)?;
                if let Some(index) = right_index {
                    self.learn(index, &left_ty)?;
                }
                let (right_s, right_ty) = self.bind_scalar(right, depth)?;
                return cmp_pair(left_s, left_ty, op, right_s, right_ty);
            }
            if left_bare && right_bare {
                let left_index = self.bare_slot(left)?;
                let right_index = self.bare_slot(right)?;
                if let (Some(left_index), Some(right_index)) = (left_index, right_index) {
                    if self.known(left_index) && !self.known(right_index) {
                        let ty = self.param_ty(left_index)?;
                        self.learn(right_index, &ty)?;
                    } else if self.known(right_index) && !self.known(left_index) {
                        let ty = self.param_ty(right_index)?;
                        self.learn(left_index, &ty)?;
                    }
                }
            }
        }
        let (left_s, left_ty) = self.bind_scalar(left, depth)?;
        let (right_s, right_ty) = self.bind_scalar(right, depth)?;
        cmp_pair(left_s, left_ty, op, right_s, right_ty)
    }

    fn bare_slot(&mut self, expr: &ScalarExpr) -> Result<Option<u32>> {
        match expr {
            ScalarExpr::ParamPos(index) => Ok(Some(*index)),
            ScalarExpr::ParamNamed(name) => Ok(Some(self.named_slot(name)?)),
            _ => Ok(None),
        }
    }

    fn known(&self, index: u32) -> bool {
        self.params.get(index as usize).is_some()
            || self
                .inferred
                .as_ref()
                .is_some_and(|slots| slots.get(index as usize).is_some_and(Option::is_some))
    }

    fn learn(&mut self, index: u32, ty: &TypeRef) -> Result<()> {
        let Some(slots) = self.inferred.as_mut() else {
            return Ok(());
        };
        let slot = usize::try_from(index).map_err(|_| type_err("parameter index overflow"))?;
        if slots.len() <= slot {
            slots.resize(slot + 1, None);
        }
        match &slots[slot] {
            None => slots[slot] = Some(ty.clone()),
            Some(prev) if prev == ty => {}
            Some(_) => {
                return Err(type_err(format!(
                    "parameter ${} has conflicting types",
                    index.saturating_add(1)
                )));
            }
        }
        Ok(())
    }

    fn param_ty(&self, index: u32) -> Result<TypeRef> {
        if let Some(ty) = self.params.get(index as usize) {
            return Ok(ty.clone());
        }
        if let Some(slots) = &self.inferred {
            if let Some(Some(ty)) = slots.get(index as usize) {
                return Ok(ty.clone());
            }
            return Err(type_err(format!(
                "parameter ${} is ambiguous",
                index.saturating_add(1)
            )));
        }
        Err(type_err(format!(
            "parameter ${} is not bound",
            index.saturating_add(1)
        )))
    }

    fn named_slot(&mut self, name: &Ident) -> Result<u32> {
        if let Some(index) = self.named.get(name) {
            return Ok(*index);
        }
        let index = self.next_named;
        self.next_named = index
            .checked_add(1)
            .ok_or_else(|| type_err("parameter index overflow"))?;
        self.named.insert(name.clone(), index);
        Ok(index)
    }
}

fn arm_unreachable(
    total: bool,
    covered: &BTreeSet<u32>,
    variant_total: Option<usize>,
    coverage: &Coverage,
) -> bool {
    if total || variant_total.is_some_and(|count| covered.len() == count) {
        return true;
    }
    match coverage {
        Coverage::Variant(ord) | Coverage::Partial { variant: Some(ord) } => covered.contains(ord),
        Coverage::Total | Coverage::Partial { variant: None } => false,
    }
}

fn covers_type(coverage: &Coverage, ty: &TypeRef, types: &TypeEnv) -> bool {
    match coverage {
        Coverage::Total => true,
        Coverage::Partial { .. } => false,
        Coverage::Variant(ord) => match types.instantiation(ty) {
            Some(Instantiation { variants, .. }) => variants.len() == 1 && *ord == 0,
            None => false,
        },
    }
}

fn spec_fields(spec: &crate::ast::VariantDef) -> Result<Vec<(Ident, TypeRef, u16)>> {
    let mut fields = Vec::with_capacity(spec.fields.len());
    for (index, (name, ty)) in spec.fields.iter().enumerate() {
        fields.push((name.clone(), ty.clone(), ord(index)?));
    }
    Ok(fields)
}

enum SumKind {
    Sum,
    Possrep,
    Missing,
}

fn open<'a>(
    snap: &'a mut CatalogSnapshot,
    named: &'a mut BTreeMap<Ident, u32>,
    next_named: u32,
) -> Ctx<'a> {
    Ctx {
        rels: &snap.rels,
        types: &mut snap.types,
        params: &snap.params,
        named,
        next_named,
        withs: Vec::new(),
        views: Vec::new(),
        operators: &snap.operators,
        op_stack: Vec::new(),
        op_params: Vec::new(),
        local: false,
        heading: None,
        binders: Vec::new(),
        outers: Vec::new(),
        inferred: None,
    }
}

fn concrete_slots(slots: Vec<Option<TypeRef>>) -> Result<Vec<TypeRef>> {
    let mut out = Vec::with_capacity(slots.len());
    for (index, slot) in slots.into_iter().enumerate() {
        match slot {
            Some(ty) => out.push(ty),
            None => {
                return Err(type_err(format!(
                    "parameter ${} is ambiguous",
                    index.saturating_add(1)
                )));
            }
        }
    }
    Ok(out)
}

fn is_bare_param(expr: &ScalarExpr) -> bool {
    matches!(expr, ScalarExpr::ParamPos(_) | ScalarExpr::ParamNamed(_))
}

fn cmp_pair(
    left_s: BoundScalar,
    left_ty: TypeRef,
    op: crate::ast::CmpOp,
    right_s: BoundScalar,
    right_ty: TypeRef,
) -> Result<BoundBool> {
    if left_ty != right_ty {
        return Err(type_err("comparison operands have different types"));
    }
    Ok(BoundBool::Cmp(left_s, op, right_s))
}

fn initial_named(max_pos: Option<u32>) -> Result<u32> {
    match max_pos {
        None => Ok(0),
        Some(index) => index
            .checked_add(1)
            .ok_or_else(|| type_err("parameter index overflow")),
    }
}

enum SetKind {
    Union,
    Minus,
    Intersect,
}

fn finished(heading: Heading, kind: BoundKind) -> Bound {
    let keys = super::keys::infer_keys(&kind);
    Bound {
        heading,
        keys,
        kind,
    }
}

fn write_target(write: &Write) -> &Ident {
    match write {
        Write::Assign { target, .. }
        | Write::Insert { target, .. }
        | Write::Delete { target, .. }
        | Write::Update { target, .. } => target,
    }
}

fn agg_arg(agg: &AggItem) -> Result<&ScalarExpr> {
    agg.arg
        .as_ref()
        .ok_or_else(|| type_err("aggregate needs an argument"))
}

fn heading_attrs(heading: &Heading) -> Vec<(Ident, TypeRef)> {
    heading
        .attrs()
        .iter()
        .map(|attr| (attr.name.clone(), attr.ty.clone()))
        .collect()
}

fn shared<'a>(left: &'a Heading, right: &'a Heading) -> impl Iterator<Item = &'a Ident> {
    left.attrs()
        .iter()
        .filter(|attr| right.get(&attr.name).is_some())
        .map(|attr| &attr.name)
}

fn join_pairs(left: &Heading, right: &Heading) -> Result<Vec<(u16, u16)>> {
    let mut on = Vec::new();
    for attr in left.attrs() {
        if let Some(other) = right.get(&attr.name) {
            if other.ty != attr.ty {
                return Err(type_err(format!(
                    "join attribute `{}` has two types",
                    attr.name
                )));
            }
            on.push((attr.ordinal, other.ordinal));
        }
    }
    Ok(on)
}

fn join_heading(left: &Heading, right: &Heading) -> Result<(Heading, Vec<(u16, u16)>)> {
    let on = join_pairs(left, right)?;
    let mut attrs = heading_attrs(left);
    for attr in right.attrs() {
        if left.get(&attr.name).is_none() {
            attrs.push((attr.name.clone(), attr.ty.clone()));
        }
    }
    Ok((Heading::try_new(attrs)?, on))
}

fn concat_heading(left: &Heading, right: &Heading) -> Result<Heading> {
    let mut attrs = heading_attrs(left);
    attrs.extend(heading_attrs(right));
    Heading::try_new(attrs)
}

fn rename_heading(heading: &Heading, map: &[(Ident, Ident)]) -> Result<Heading> {
    let mut sources = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for (from, to) in map {
        if heading.get(from).is_none() {
            return Err(type_err(format!("unknown attribute `{from}`")));
        }
        if !sources.insert(from) {
            return Err(type_err(format!("attribute `{from}` is renamed twice")));
        }
        if !targets.insert(to) {
            return Err(type_err(format!("rename target `{to}` is repeated")));
        }
    }
    let mut attrs = Vec::with_capacity(heading.len());
    for attr in heading.attrs() {
        if let Some((_, to)) = map.iter().find(|(from, _)| from == &attr.name) {
            attrs.push(((*to).clone(), attr.ty.clone()));
        } else if targets.contains(&attr.name) {
            return Err(type_err(format!("rename target `{}` collides", attr.name)));
        } else {
            attrs.push((attr.name.clone(), attr.ty.clone()));
        }
    }
    Heading::try_new(attrs)
}

fn pack_heading(
    input: &Heading,
    cols: &[Ident],
    as_name: &Ident,
    relation: bool,
) -> Result<(Heading, Vec<u16>)> {
    let mut packed_names = BTreeSet::new();
    let mut packed = Vec::new();
    let mut nested_attrs = Vec::new();
    for name in cols {
        let attr = input
            .get(name)
            .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))?;
        if !packed_names.insert(name.clone()) {
            return Err(type_err(format!("duplicate attribute `{name}`")));
        }
        packed.push(attr.ordinal);
        nested_attrs.push((name.clone(), attr.ty.clone()));
    }
    let nested = Heading::try_new(nested_attrs)?;
    let nested_ty = if relation {
        TypeRef::Relation(nested)
    } else {
        TypeRef::Tuple(nested)
    };
    let mut attrs = Vec::new();
    for attr in input.attrs() {
        if packed_names.contains(&attr.name) {
            continue;
        }
        if &attr.name == as_name {
            return Err(type_err(format!("duplicate attribute `{as_name}`")));
        }
        attrs.push((attr.name.clone(), attr.ty.clone()));
    }
    attrs.push((as_name.clone(), nested_ty));
    Ok((Heading::try_new(attrs)?, packed))
}

fn unpack_heading(input: &Heading, name: &Ident, relation: bool) -> Result<(Heading, u16)> {
    let found = input
        .get(name)
        .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))?;
    let nested = match &found.ty {
        TypeRef::Relation(heading) if relation => heading.clone(),
        TypeRef::Tuple(heading) if !relation => heading.clone(),
        _ => {
            return Err(type_err(format!(
                "`{name}` is not a {} value",
                if relation { "relation" } else { "tuple" }
            )));
        }
    };
    for inner in nested.attrs() {
        if input.get(&inner.name).is_some() {
            return Err(type_err(format!(
                "ungrouped attribute `{}` collides with an outer name",
                inner.name
            )));
        }
    }
    let mut attrs = Vec::new();
    for outer in input.attrs() {
        if &outer.name == name {
            for inner in nested.attrs() {
                attrs.push((inner.name.clone(), inner.ty.clone()));
            }
        } else {
            attrs.push((outer.name.clone(), outer.ty.clone()));
        }
    }
    Ok((Heading::try_new(attrs)?, found.ordinal))
}

fn lit_value(lit: &crate::ast::Literal) -> Result<(crate::value::Value, TypeRef)> {
    Ok(match lit {
        crate::ast::Literal::Bool(value) => (crate::value::Value::Bool(*value), builtin("Bool")),
        crate::ast::Literal::Int(value) => (crate::value::Value::Int(*value), builtin("Int")),
        crate::ast::Literal::Text(value) => {
            (crate::value::Value::Text(value.clone()), builtin("Text"))
        }
        crate::ast::Literal::Bytes(value) => {
            (crate::value::Value::Bytes(value.clone()), builtin("Bytes"))
        }
        crate::ast::Literal::Dec {
            minor,
            precision,
            scale,
        } => (
            crate::value::Value::dec(*minor, *precision, *scale)?,
            TypeRef::dec(*precision, *scale)?,
        ),
    })
}

fn binary_ty(op: BinOp, left: &TypeRef, right: &TypeRef) -> Result<TypeRef> {
    match op {
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
            if left != right || !is_numeric(left) {
                return Err(type_err("arithmetic expects Int or Dec"));
            }
            Ok(left.clone())
        }
        BinOp::Concat => {
            if left != right || *left != builtin("Text") {
                return Err(type_err("concatenation expects Text"));
            }
            Ok(builtin("Text"))
        }
    }
}

fn castable(types: &TypeEnv, source: &TypeRef, target: &TypeRef) -> bool {
    if source == target {
        return true;
    }
    match (source, target) {
        (TypeRef::Named { name, args }, TypeRef::Dec { .. })
            if args.is_empty() && name.as_str() == "Int" =>
        {
            true
        }
        (TypeRef::Dec { .. }, TypeRef::Named { name, args })
            if args.is_empty() && name.as_str() == "Int" =>
        {
            true
        }
        (TypeRef::Dec { .. }, TypeRef::Dec { .. }) => true,
        (_, TypeRef::Named { name, args }) if args.is_empty() => match types.decls.get(name) {
            Some(Decl::Possrep(decl)) => &decl.rep == source,
            _ => false,
        },
        _ => false,
    }
}

fn is_numeric(ty: &TypeRef) -> bool {
    match ty {
        TypeRef::Dec { .. } => true,
        TypeRef::Named { name, args } => args.is_empty() && name.as_str() == "Int",
        _ => false,
    }
}

fn builtin(name: &'static str) -> TypeRef {
    TypeRef::named(Ident::builtin(name))
}

fn ord(index: usize) -> Result<u16> {
    u16::try_from(index).map_err(|_| type_err("too many attributes"))
}

fn deepen(depth: u32) -> Result<u32> {
    if depth >= MAX_BIND_DEPTH {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::PlanNodes),
            format!("expression is nested {depth} deep"),
        ));
    }
    Ok(depth + 1)
}

fn type_err(message: impl Into<String>) -> Error {
    Error::type_error(message)
}

fn orders_relation(heading: &Heading, keys: &Option<Vec<Vec<u16>>>, by: &[u16]) -> bool {
    let covered: BTreeSet<u16> = by.iter().copied().collect();
    if heading
        .attrs()
        .iter()
        .all(|attr| covered.contains(&attr.ordinal))
    {
        return true;
    }
    keys.as_ref().is_some_and(|keys| {
        keys.iter()
            .any(|key| key.iter().all(|ord| covered.contains(ord)))
    })
}

fn unsupported(what: &'static str) -> Error {
    Error::new(
        ErrorKind::Unsupported(what),
        format!("{what} is not implemented"),
    )
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

fn clashes_with_type(types: &TypeEnv, name: &Ident) -> bool {
    matches!(name.as_str(), "Bool" | "Int" | "Text" | "Bytes" | "Option")
        || types.decls.contains_key(name)
}

fn bool_as_scalar(pred: BoundBool) -> BoundScalar {
    BoundScalar::If(
        Box::new(pred),
        Box::new(BoundScalar::Lit(Value::Bool(true))),
        Box::new(BoundScalar::Lit(Value::Bool(false))),
    )
}

fn type_label(ty: &TypeRef) -> String {
    match ty {
        TypeRef::Named { name, args } if args.is_empty() => name.as_str().to_owned(),
        TypeRef::Named { name, args } => {
            let mut out = name.as_str().to_owned();
            out.push('<');
            for (index, arg) in args.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&type_label(arg));
            }
            out.push('>');
            out
        }
        TypeRef::Dec { precision, scale } => format!("Dec({precision},{scale})"),
        TypeRef::Relation(_) => "RELATION".to_owned(),
        TypeRef::Tuple(_) => "TUPLE".to_owned(),
    }
}

enum Inlined {
    Scalar(BoundScalar, TypeRef),
    Bool(BoundBool),
    Rel(Bound),
}

fn max_param_scalar(expr: &ScalarExpr) -> Result<Option<u32>> {
    let mut max = None;
    walk_scalar(expr, &mut max)?;
    Ok(max)
}

fn max_param_rel(expr: &RelExpr) -> Result<Option<u32>> {
    let mut max = None;
    walk_rel(expr, &mut max)?;
    Ok(max)
}

fn max_param_writes(writes: &[Write]) -> Result<Option<u32>> {
    let mut max = None;
    for write in writes {
        match write {
            Write::Assign { expr, .. } | Write::Insert { expr, .. } => walk_rel(expr, &mut max)?,
            Write::Delete { pred, .. } => {
                if let Some(pred) = pred {
                    walk_bool(pred, &mut max)?;
                }
            }
            Write::Update { pred, sets, .. } => {
                if let Some(pred) = pred {
                    walk_bool(pred, &mut max)?;
                }
                for (_, expr) in sets {
                    walk_scalar(expr, &mut max)?;
                }
            }
        }
    }
    Ok(max)
}

fn max_param_bool(expr: &BoolExpr) -> Result<Option<u32>> {
    let mut max = None;
    walk_bool(expr, &mut max)?;
    Ok(max)
}

fn note_param(max: &mut Option<u32>, index: u32) {
    *max = Some(max.map_or(index, |seen| seen.max(index)));
}

fn walk_rel(expr: &RelExpr, max: &mut Option<u32>) -> Result<()> {
    match expr {
        RelExpr::Var(_) | RelExpr::Dee | RelExpr::Dum | RelExpr::Current => Ok(()),
        RelExpr::Apply { args, .. } => {
            for arg in args {
                walk_scalar(arg, max)?;
            }
            Ok(())
        }
        RelExpr::Literal { tuples, .. } => {
            for tuple in tuples {
                for (_, expr) in &tuple.fields {
                    walk_scalar(expr, max)?;
                }
            }
            Ok(())
        }
        RelExpr::Let { value, body, .. } => {
            walk_rel(value, max)?;
            walk_rel(body, max)
        }
        RelExpr::Project { input, .. }
        | RelExpr::Rename { input, .. }
        | RelExpr::Ungroup { input, .. }
        | RelExpr::Unwrap { input, .. } => walk_rel(input, max),
        RelExpr::Restrict { input, pred } => {
            walk_rel(input, max)?;
            walk_bool(pred, max)
        }
        RelExpr::Join(left, right)
        | RelExpr::Times(left, right)
        | RelExpr::Union(left, right)
        | RelExpr::Minus(left, right)
        | RelExpr::Intersect(left, right)
        | RelExpr::Matching(left, right)
        | RelExpr::NotMatching(left, right) => {
            walk_rel(left, max)?;
            walk_rel(right, max)
        }
        RelExpr::Extend { input, items } => {
            walk_rel(input, max)?;
            for (_, expr) in items {
                walk_scalar(expr, max)?;
            }
            Ok(())
        }
        RelExpr::Summarize { input, aggs, .. } => {
            walk_rel(input, max)?;
            for agg in aggs {
                if let Some(arg) = &agg.arg {
                    walk_scalar(arg, max)?;
                }
            }
            Ok(())
        }
        RelExpr::Group { input, .. }
        | RelExpr::Wrap { input, .. }
        | RelExpr::TClose { input, .. } => walk_rel(input, max),
        RelExpr::Top {
            input, from, to, ..
        } => {
            walk_rel(input, max)?;
            walk_scalar(from, max)?;
            walk_scalar(to, max)
        }
    }
}

fn walk_bool(expr: &BoolExpr, max: &mut Option<u32>) -> Result<()> {
    match expr {
        BoolExpr::Lit(_) => Ok(()),
        BoolExpr::Value(scalar) => walk_scalar(scalar, max),
        BoolExpr::Not(inner) => walk_bool(inner, max),
        BoolExpr::And(left, right) | BoolExpr::Or(left, right) => {
            walk_bool(left, max)?;
            walk_bool(right, max)
        }
        BoolExpr::Cmp(left, _, right) | BoolExpr::StartsWith(left, right) => {
            walk_scalar(left, max)?;
            walk_scalar(right, max)
        }
        BoolExpr::RelCmp(left, _, right) => {
            walk_rel(left, max)?;
            walk_rel(right, max)
        }
        BoolExpr::Exists(inner) => walk_rel(inner, max),
        BoolExpr::Is { scrutinee, .. } => walk_scalar(scrutinee, max),
        BoolExpr::Case { scrutinee, arms } => {
            walk_scalar(scrutinee, max)?;
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    walk_bool(guard, max)?;
                }
                match &arm.body {
                    CaseBody::Scalar(expr) => walk_scalar(expr, max)?,
                    CaseBody::Bool(expr) => walk_bool(expr, max)?,
                }
            }
            Ok(())
        }
    }
}

fn walk_scalar(expr: &ScalarExpr, max: &mut Option<u32>) -> Result<()> {
    match expr {
        ScalarExpr::Attr { .. } | ScalarExpr::Lit(_) | ScalarExpr::ParamNamed(_) => Ok(()),
        ScalarExpr::ParamPos(index) => {
            note_param(max, *index);
            Ok(())
        }
        ScalarExpr::Selector { arg, .. }
        | ScalarExpr::The(arg)
        | ScalarExpr::Unary { expr: arg, .. } => walk_scalar(arg, max),
        ScalarExpr::Apply { args, .. } => {
            for arg in args {
                walk_scalar(arg, max)?;
            }
            Ok(())
        }
        ScalarExpr::Cast { expr, .. } => walk_scalar(expr, max),
        ScalarExpr::Binary { left, right, .. } => {
            walk_scalar(left, max)?;
            walk_scalar(right, max)
        }
        ScalarExpr::If { cond, then_, else_ } => {
            walk_bool(cond, max)?;
            walk_scalar(then_, max)?;
            walk_scalar(else_, max)
        }
        ScalarExpr::Construct { fields, .. } => {
            for (_, expr) in fields {
                walk_scalar(expr, max)?;
            }
            Ok(())
        }
        ScalarExpr::Case { scrutinee, arms } => {
            walk_scalar(scrutinee, max)?;
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    walk_bool(guard, max)?;
                }
                match &arm.body {
                    CaseBody::Scalar(expr) => walk_scalar(expr, max)?,
                    CaseBody::Bool(expr) => walk_bool(expr, max)?,
                }
            }
            Ok(())
        }
        ScalarExpr::Tuple(fields) => {
            for (_, expr) in fields {
                walk_scalar(expr, max)?;
            }
            Ok(())
        }
        ScalarExpr::Rel(expr) => walk_rel(expr, max),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Bound, BoundBool, BoundKind, BoundScalar, CatalogSnapshot, RelId, RelKind, StoredRel,
        TypeEnv,
    };
    use super::{bind_constraint, bind_query, bind_writes, param_slot};
    use crate::ast::{
        BoolExpr, CaseArm, CaseBody, CmpOp, FieldPat, Pattern, ProjectList, RelExpr, ScalarExpr,
        Statement, VariantDef, Write,
    };
    use crate::builder::{
        attr, case_expr, construct, dee, lit_int, lit_text, param, rel, type_app, union_type,
    };
    use crate::error::{ErrorKind, LimitKind, Result};
    use crate::value::{Heading, Ident, TypeRef};

    fn id(name: &str) -> Ident {
        Ident::new(name).expect(name)
    }

    fn int_ty() -> TypeRef {
        TypeRef::named(Ident::builtin("Int"))
    }

    fn text_ty() -> TypeRef {
        TypeRef::named(Ident::builtin("Text"))
    }

    fn ints(names: &[&str]) -> Heading {
        Heading::try_new(names.iter().map(|name| (id(name), int_ty())).collect()).expect("heading")
    }

    fn base(snap: &mut CatalogSnapshot, name: &str, heading: Heading) {
        let offset = u32::try_from(snap.rels.len()).expect("rel id");
        snap.rels.insert(
            id(name),
            StoredRel {
                id: RelId(15 + offset),
                heading,
                kind: RelKind::Base,
                view: None,
                keys: Vec::new(),
            },
        );
    }

    fn define(types: &mut TypeEnv, stmt: Statement) {
        let Statement::TypeDef(def) = stmt else {
            panic!("type definition");
        };
        types.define(&def).expect("define");
    }

    fn shape(types: &mut TypeEnv) {
        define(
            types,
            union_type(
                "Shape",
                &[],
                &[
                    VariantDef {
                        name: id("Circle"),
                        fields: vec![(id("radius"), int_ty())],
                    },
                    VariantDef {
                        name: id("Point"),
                        fields: Vec::new(),
                    },
                ],
                None,
            )
            .expect("shape"),
        );
    }

    fn extend_scalar(snap: &mut CatalogSnapshot, expr: ScalarExpr) -> Result<Bound> {
        let query = dee().extend("v", expr).finish().expect("extend");
        bind_query(snap, &query)
    }

    fn item(bound: &Bound) -> &BoundScalar {
        match &bound.kind {
            BoundKind::Extend { items, .. } => &items[0],
            other => panic!("extend, got {other:?}"),
        }
    }

    fn circle_arm(guard: Option<BoolExpr>, body: i64) -> CaseArm {
        CaseArm {
            pattern: Pattern::Variant {
                ty: id("Shape"),
                args: Vec::new(),
                variant: id("Circle"),
                fields: vec![FieldPat {
                    field: id("radius"),
                    pat: Some(Box::new(Pattern::Wild)),
                }],
            },
            guard: guard.map(Box::new),
            body: CaseBody::Scalar(Box::new(lit_int(body))),
        }
    }

    fn point_arm() -> CaseArm {
        CaseArm {
            pattern: Pattern::Variant {
                ty: id("Shape"),
                args: Vec::new(),
                variant: id("Point"),
                fields: Vec::new(),
            },
            guard: None,
            body: CaseBody::Scalar(Box::new(lit_int(0))),
        }
    }

    fn wild_arm(body: i64) -> CaseArm {
        CaseArm {
            pattern: Pattern::Wild,
            guard: None,
            body: CaseBody::Scalar(Box::new(lit_int(body))),
        }
    }

    fn case_on_point(arms: Vec<CaseArm>) -> ScalarExpr {
        case_expr(
            construct(TypeRef::named(id("Shape")), "Point", &[]).expect("point"),
            arms,
        )
    }

    #[test]
    fn parameters_are_zero_based_and_named_follow_positionals() {
        assert!(matches!(
            param_slot(0).expect_err("zero").kind,
            ErrorKind::Type
        ));
        assert_eq!(param_slot(1).expect("one"), 0);
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a"]));
        let positional = rel("R")
            .restrict(BoolExpr::Cmp(
                attr("a").expect("a"),
                CmpOp::Eq,
                param(1).expect("param"),
            ))
            .finish()
            .expect("query");
        assert!(matches!(
            bind_query(&mut snap, &positional)
                .expect_err("unbound")
                .kind,
            ErrorKind::Type
        ));
        // `$1` is index 0. The caller supplies the type; the binder does not invent one.
        snap.params = vec![int_ty()];
        snap.rels.get_mut(&id("R")).expect("r").keys = vec![vec![0]];
        let bound = bind_query(&mut snap, &positional).expect("bind");
        assert_eq!(bound.keys, Some(vec![vec![0]]));
        match &bound.kind {
            BoundKind::Restrict { pred, .. } => {
                assert!(matches!(
                    pred,
                    BoundBool::Cmp(_, CmpOp::Eq, BoundScalar::Param(0))
                ));
            }
            other => panic!("restrict, got {other:?}"),
        }
        let mixed = rel("R")
            .restrict(BoolExpr::And(
                Box::new(BoolExpr::Cmp(
                    attr("a").expect("a"),
                    CmpOp::Eq,
                    param(2).expect("param"),
                )),
                Box::new(BoolExpr::Cmp(
                    attr("a").expect("a"),
                    CmpOp::Eq,
                    ScalarExpr::ParamNamed(id("name")),
                )),
            ))
            .finish()
            .expect("query");
        // `$2` is index 1. `:name` takes the next slot, so the declared list is length 3.
        snap.params = vec![int_ty(), int_ty(), int_ty()];
        let bound = bind_query(&mut snap, &mixed).expect("bind");
        match &bound.kind {
            BoundKind::Restrict { pred, .. } => match pred {
                BoundBool::And(left, right) => {
                    assert!(matches!(
                        left.as_ref(),
                        BoundBool::Cmp(_, _, BoundScalar::Param(1))
                    ));
                    assert!(matches!(
                        right.as_ref(),
                        BoundBool::Cmp(_, _, BoundScalar::Param(2))
                    ));
                }
                other => panic!("and, got {other:?}"),
            },
            other => panic!("restrict, got {other:?}"),
        }
    }

    #[test]
    fn option_instantiations_reject_the_bare_template_and_deep_nesting() {
        let mut snap = CatalogSnapshot::new();
        let some = construct(
            type_app("Option", &[int_ty()]).expect("app"),
            "Some",
            &[("value", lit_int(1))],
        )
        .expect("some");
        let bound = extend_scalar(&mut snap, some).expect("bind");
        assert_eq!(bound.keys, Some(vec![vec![]]));
        let BoundScalar::Construct {
            type_id,
            variant_ord,
            ..
        } = item(&bound)
        else {
            panic!("construct");
        };
        assert!(*type_id >= 100);
        assert_ne!(*type_id, 10);
        assert_eq!(*variant_ord, 1);
        let key = TypeRef::app(Ident::builtin("Option"), vec![int_ty()]);
        let inst = snap.types.instantiation(&key).expect("inst");
        assert_eq!(inst.type_id, *type_id);
        assert_eq!(inst.variants[1].fields[0].1, int_ty());

        let bare = construct(TypeRef::named(id("Option")), "None", &[]).expect("bare");
        assert!(matches!(
            extend_scalar(&mut snap, bare).expect_err("template").kind,
            ErrorKind::Type
        ));
        let wrong = construct(
            type_app("Option", &[int_ty(), int_ty()]).expect("arity"),
            "None",
            &[],
        )
        .expect("wrong");
        assert!(matches!(
            extend_scalar(&mut snap, wrong).expect_err("arity").kind,
            ErrorKind::Type
        ));
        let missing =
            construct(type_app("Option", &[int_ty()]).expect("app"), "Some", &[]).expect("missing");
        assert!(matches!(
            extend_scalar(&mut snap, missing).expect_err("field").kind,
            ErrorKind::Type
        ));
        let unknown = construct(
            type_app("Option", &[int_ty()]).expect("app"),
            "Some",
            &[("value", lit_int(1)), ("extra", lit_int(2))],
        )
        .expect("extra");
        assert!(matches!(
            extend_scalar(&mut snap, unknown).expect_err("extra").kind,
            ErrorKind::Type
        ));
        let duplicate = ScalarExpr::Construct {
            ty: id("Option"),
            args: vec![int_ty()],
            variant: id("Some"),
            fields: vec![(id("value"), lit_int(1)), (id("value"), lit_int(2))],
        };
        assert!(matches!(
            extend_scalar(&mut snap, duplicate).expect_err("dup").kind,
            ErrorKind::Type
        ));
        let wrong_ty = construct(
            type_app("Option", &[int_ty()]).expect("app"),
            "Some",
            &[("value", lit_text("x"))],
        )
        .expect("text");
        assert!(matches!(
            extend_scalar(&mut snap, wrong_ty).expect_err("type").kind,
            ErrorKind::Type
        ));

        let mut deep = int_ty();
        for _ in 0..8 {
            deep = TypeRef::app(Ident::builtin("Option"), vec![deep]);
        }
        let TypeRef::Named { name, args } = deep.clone() else {
            panic!("named");
        };
        let eight = ScalarExpr::Construct {
            ty: name,
            args,
            variant: id("None"),
            fields: Vec::new(),
        };
        extend_scalar(&mut snap, eight).expect("depth 8");
        let nine = TypeRef::app(Ident::builtin("Option"), vec![deep]);
        let TypeRef::Named { name, args } = nine else {
            panic!("named");
        };
        let nine = ScalarExpr::Construct {
            ty: name,
            args,
            variant: id("None"),
            fields: Vec::new(),
        };
        assert!(matches!(
            extend_scalar(&mut snap, nine).expect_err("depth").kind,
            ErrorKind::Limits(LimitKind::Depth)
        ));
    }

    #[test]
    fn case_coverage_follows_guards_and_binder_scope() {
        let mut snap = CatalogSnapshot::new();
        shape(&mut snap.types);
        let guarded = case_on_point(vec![circle_arm(Some(BoolExpr::Lit(true)), 1)]);
        assert!(matches!(
            extend_scalar(&mut snap, guarded).expect_err("guard").kind,
            ErrorKind::Type
        ));
        let unreachable =
            case_on_point(vec![circle_arm(None, 1), circle_arm(None, 2), wild_arm(0)]);
        assert!(matches!(
            extend_scalar(&mut snap, unreachable).expect_err("arm").kind,
            ErrorKind::Type
        ));
        let covered = case_on_point(vec![
            circle_arm(Some(BoolExpr::Lit(true)), 1),
            circle_arm(None, 2),
            wild_arm(0),
        ]);
        let bound = extend_scalar(&mut snap, covered).expect("guarded then total");
        assert_eq!(bound.keys, Some(vec![vec![]]));

        let omitted = case_expr(
            construct(type_app("Option", &[int_ty()]).expect("app"), "None", &[]).expect("none"),
            vec![
                CaseArm {
                    pattern: Pattern::Variant {
                        ty: id("Option"),
                        args: Vec::new(),
                        variant: id("None"),
                        fields: Vec::new(),
                    },
                    guard: None,
                    body: CaseBody::Scalar(Box::new(lit_int(0))),
                },
                CaseArm {
                    pattern: Pattern::Variant {
                        ty: id("Option"),
                        args: Vec::new(),
                        variant: id("Some"),
                        fields: vec![FieldPat {
                            field: id("value"),
                            pat: Some(Box::new(Pattern::Wild)),
                        }],
                    },
                    guard: None,
                    body: CaseBody::Scalar(Box::new(lit_int(1))),
                },
            ],
        );
        extend_scalar(&mut snap, omitted).expect("omitted args");
        let wrong_args = case_expr(
            construct(type_app("Option", &[int_ty()]).expect("app"), "None", &[]).expect("none"),
            vec![CaseArm {
                pattern: Pattern::Variant {
                    ty: id("Option"),
                    args: vec![text_ty()],
                    variant: id("None"),
                    fields: Vec::new(),
                },
                guard: None,
                body: CaseBody::Scalar(Box::new(lit_int(0))),
            }],
        );
        assert!(matches!(
            extend_scalar(&mut snap, wrong_args).expect_err("args").kind,
            ErrorKind::Type
        ));

        let hidden = case_expr(
            construct(
                type_app("Option", &[int_ty()]).expect("app"),
                "Some",
                &[("value", lit_int(1))],
            )
            .expect("some"),
            vec![
                CaseArm {
                    pattern: Pattern::Variant {
                        ty: id("Option"),
                        args: Vec::new(),
                        variant: id("Some"),
                        fields: vec![FieldPat {
                            field: id("value"),
                            pat: Some(Box::new(Pattern::Bind(id("r")))),
                        }],
                    },
                    guard: None,
                    body: CaseBody::Scalar(Box::new(attr("r").expect("r"))),
                },
                CaseArm {
                    pattern: Pattern::Variant {
                        ty: id("Option"),
                        args: Vec::new(),
                        variant: id("None"),
                        fields: Vec::new(),
                    },
                    guard: None,
                    body: CaseBody::Scalar(Box::new(attr("r").expect("r"))),
                },
                wild_arm(0),
            ],
        );
        assert!(matches!(
            extend_scalar(&mut snap, hidden).expect_err("scope").kind,
            ErrorKind::Type
        ));
        let both = case_on_point(vec![circle_arm(None, 1), point_arm()]);
        extend_scalar(&mut snap, both).expect("both variants");

        base(&mut snap, "R", ints(&["r"]));
        let query = rel("R")
            .extend(
                "n",
                case_on_point(vec![CaseArm {
                    pattern: Pattern::Bind(id("r")),
                    guard: None,
                    body: CaseBody::Scalar(Box::new(lit_int(1))),
                }]),
            )
            .finish()
            .expect("extend");
        assert!(matches!(
            bind_query(&mut snap, &query).expect_err("collide").kind,
            ErrorKind::Type
        ));
    }

    #[test]
    fn correlation_and_qualified_attributes_are_unsupported() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a"]));
        base(&mut snap, "S", ints(&["b"]));
        let qualified = rel("R")
            .restrict(BoolExpr::Cmp(
                ScalarExpr::Attr {
                    qualifier: Some(id("R")),
                    name: id("a"),
                },
                CmpOp::Eq,
                lit_int(1),
            ))
            .finish()
            .expect("query");
        assert!(matches!(
            bind_query(&mut snap, &qualified).expect_err("qual").kind,
            ErrorKind::Unsupported("qualified attribute")
        ));
        let outer = rel("R")
            .restrict(BoolExpr::Exists(Box::new(
                rel("S")
                    .restrict(BoolExpr::Cmp(attr("a").expect("a"), CmpOp::Eq, lit_int(1)))
                    .finish()
                    .expect("inner"),
            )))
            .finish()
            .expect("query");
        assert!(matches!(
            bind_query(&mut snap, &outer).expect_err("corr").kind,
            ErrorKind::Unsupported("correlation")
        ));
        let inner = rel("R")
            .restrict(BoolExpr::Exists(Box::new(
                rel("S")
                    .restrict(BoolExpr::Cmp(attr("b").expect("b"), CmpOp::Eq, lit_int(1)))
                    .finish()
                    .expect("inner"),
            )))
            .finish()
            .expect("query");
        let bound = bind_query(&mut snap, &inner).expect("inner name");
        assert_eq!(bound.keys, Some(Vec::new()));
    }

    #[test]
    fn writes_stay_sugar_and_views_are_inlined() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a", "b"]));
        base(&mut snap, "S", ints(&["a", "b"]));
        let deleted = bind_writes(
            &mut snap,
            &[Write::Delete {
                target: id("R"),
                pred: None,
            }],
        )
        .expect("delete");
        assert!(deleted.keys.is_none());
        assert!(matches!(
            deleted.kind,
            BoundKind::Delete {
                pred: BoundBool::Lit(true),
                ..
            }
        ));
        let updated = bind_writes(
            &mut snap,
            &[Write::Update {
                target: id("R"),
                pred: None,
                sets: vec![(id("a"), lit_int(1))],
            }],
        )
        .expect("update");
        assert!(matches!(
            updated.kind,
            BoundKind::Update {
                pred: BoundBool::Lit(true),
                ..
            }
        ));
        let assigned = bind_writes(
            &mut snap,
            &[Write::Assign {
                target: id("R"),
                expr: RelExpr::Union(
                    Box::new(RelExpr::Var(id("R"))),
                    Box::new(RelExpr::Var(id("R"))),
                ),
            }],
        )
        .expect("assign");
        match assigned.kind {
            BoundKind::Assign { input, .. } => {
                assert!(matches!(input.kind, BoundKind::Union(_, _)));
            }
            other => panic!("assign, got {other:?}"),
        }
        let several = bind_writes(
            &mut snap,
            &[
                Write::Insert {
                    target: id("R"),
                    expr: RelExpr::Var(id("R")),
                },
                Write::Delete {
                    target: id("S"),
                    pred: None,
                },
            ],
        )
        .expect("writes");
        match several.kind {
            BoundKind::Writes { arms } => {
                assert!(matches!(arms[0].kind, BoundKind::Insert { .. }));
                assert!(matches!(arms[1].kind, BoundKind::Delete { .. }));
            }
            other => panic!("writes, got {other:?}"),
        }
        assert!(matches!(
            bind_writes(
                &mut snap,
                &[
                    Write::Delete {
                        target: id("R"),
                        pred: None,
                    },
                    Write::Delete {
                        target: id("R"),
                        pred: None,
                    },
                ],
            )
            .expect_err("dup")
            .kind,
            ErrorKind::Type
        ));
        snap.rels.insert(
            id("sys.Relations"),
            StoredRel {
                id: RelId(1),
                heading: ints(&["a"]),
                kind: RelKind::System,
                view: None,
                keys: Vec::new(),
            },
        );
        let system = bind_query(&mut snap, &RelExpr::Var(id("sys.Relations"))).expect("system");
        assert!(matches!(system.kind, BoundKind::Get { rel: RelId(1) }));
        snap.rels.insert(
            id("sys.Secret"),
            StoredRel {
                id: RelId(40),
                heading: ints(&["a"]),
                kind: RelKind::Base,
                view: None,
                keys: Vec::new(),
            },
        );
        assert!(matches!(
            bind_writes(
                &mut snap,
                &[Write::Delete {
                    target: id("sys.Secret"),
                    pred: None,
                }],
            )
            .expect_err("sys")
            .kind,
            ErrorKind::Type
        ));
        snap.rels.insert(
            id("V"),
            StoredRel {
                id: RelId(41),
                heading: ints(&["a"]),
                kind: RelKind::View,
                view: Some(RelExpr::Project {
                    input: Box::new(RelExpr::Var(id("R"))),
                    cols: ProjectList::Only(vec![id("a")]),
                }),
                keys: Vec::new(),
            },
        );
        let view = bind_query(&mut snap, &RelExpr::Var(id("V"))).expect("view");
        assert!(view.keys.is_none());
        assert!(matches!(view.kind, BoundKind::Project { .. }));
        assert!(matches!(
            bind_writes(
                &mut snap,
                &[Write::Assign {
                    target: id("V"),
                    expr: RelExpr::Var(id("V")),
                }],
            )
            .expect_err("view assign")
            .kind,
            ErrorKind::Type
        ));
        snap.rels.insert(
            id("Loop"),
            StoredRel {
                id: RelId(42),
                heading: ints(&["a"]),
                kind: RelKind::View,
                view: Some(RelExpr::Var(id("Loop"))),
                keys: Vec::new(),
            },
        );
        assert!(matches!(
            bind_query(&mut snap, &RelExpr::Var(id("Loop")))
                .expect_err("recursive")
                .kind,
            ErrorKind::Type
        ));
    }

    #[test]
    fn a_generic_sum_cannot_carry_a_constraint() {
        let mut types = TypeEnv::new();
        let stmt = union_type(
            "Box",
            &["T"],
            &[VariantDef {
                name: id("Mk"),
                fields: vec![(id("value"), TypeRef::named(id("T")))],
            }],
            Some(BoolExpr::Lit(true)),
        )
        .expect("box");
        let Statement::TypeDef(def) = stmt else {
            panic!("type definition");
        };
        assert!(matches!(
            types.define(&def).expect_err("generic").kind,
            ErrorKind::Type
        ));
        let _ = bind_constraint(&mut types, &int_ty(), &BoolExpr::Lit(true)).expect("local");
    }
}
