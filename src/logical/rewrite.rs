//! Rule rewrites. At most 64 passes, and a plan over 10 000 nodes is refused.
//!
//! Constant folding does not reorder conjuncts and does not drop an input that
//! can still raise. `x JOIN Dum` and `x MINUS x` fold only when the discarded
//! input is a literal or already error-free. A cardinality-changing project
//! stays above the join that needed the key.

#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeSet;

use crate::ast::{BinOp, CmpOp, RelCmpOp, UnaryOp};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_PLAN_NODES, MAX_REWRITE_ITERS, MAX_TUPLE_BYTES};
use crate::value::{Heading, RelationValue, Tuple, Value};

use super::keys::infer_op;
use super::{
    AttrRef, Bound, BoundAgg, BoundBool, BoundCaseArm, BoundCaseBody, BoundKind, BoundScalar, Op,
    OpKind,
};

/// Simplify `op`. The result agrees with the interpreter on every input the
/// original plan accepts, including inputs that raise.
pub(crate) fn rewrite(op: &Op) -> Result<Op> {
    ensure_nodes(op)?;
    let mut current = rewrite_op(op)?;
    for _ in 1..MAX_REWRITE_ITERS {
        ensure_nodes(&current)?;
        let next = rewrite_op(&current)?;
        if next == current {
            return Ok(next);
        }
        current = next;
    }
    ensure_nodes(&current)?;
    Ok(current)
}

fn ensure_nodes(op: &Op) -> Result<()> {
    let mut stack = vec![op];
    let mut count = 0usize;
    while let Some(node) = stack.pop() {
        count = count.checked_add(1).ok_or_else(too_many_nodes)?;
        if count > MAX_PLAN_NODES {
            return Err(too_many_nodes());
        }
        push_children(node, &mut stack);
    }
    Ok(())
}

fn push_children<'a>(op: &'a Op, stack: &mut Vec<&'a Op>) {
    match &op.kind {
        OpKind::Get { .. }
        | OpKind::Literal { .. }
        | OpKind::Dee
        | OpKind::Dum
        | OpKind::WithRef { .. }
        | OpKind::DeltaDelete { .. }
        | OpKind::DeltaUpdate { .. } => {}
        OpKind::Let { value, body } => {
            stack.push(value);
            stack.push(body);
        }
        OpKind::Project { input, .. }
        | OpKind::Restrict { input, .. }
        | OpKind::Rename { input }
        | OpKind::Extend { input, .. }
        | OpKind::Summarize { input, .. }
        | OpKind::Group { input, .. }
        | OpKind::TClose { input, .. }
        | OpKind::Ungroup { input, .. }
        | OpKind::Wrap { input, .. }
        | OpKind::Unwrap { input, .. }
        | OpKind::Top { input, .. }
        | OpKind::DeltaInsert { input, .. }
        | OpKind::DeltaUnion { input, .. }
        | OpKind::DeltaMinus { input, .. }
        | OpKind::Replace { input, .. } => stack.push(input),
        OpKind::Join { left, right, .. }
        | OpKind::Times { left, right }
        | OpKind::Matching { left, right, .. }
        | OpKind::NotMatching { left, right, .. } => {
            stack.push(left);
            stack.push(right);
        }
        OpKind::Union(left, right)
        | OpKind::Minus(left, right)
        | OpKind::Intersect(left, right) => {
            stack.push(left);
            stack.push(right);
        }
        OpKind::MultiWrite { arms } => stack.extend(arms.iter()),
    }
}

fn rewrite_op(op: &Op) -> Result<Op> {
    match &op.kind {
        OpKind::Get { rel } => Ok(Op {
            heading: op.heading.clone(),
            keys: op.keys.clone(),
            kind: OpKind::Get { rel: *rel },
        }),
        OpKind::Literal { rows } => Ok(stamp(Op {
            heading: op.heading.clone(),
            keys: None,
            kind: OpKind::Literal {
                rows: rows
                    .iter()
                    .map(|row| row.iter().map(fold_scalar).collect())
                    .collect(),
            },
        })),
        OpKind::Dee => Ok(stamp(Op {
            heading: op.heading.clone(),
            keys: None,
            kind: OpKind::Dee,
        })),
        OpKind::Dum => Ok(stamp(Op {
            heading: op.heading.clone(),
            keys: None,
            kind: OpKind::Dum,
        })),
        OpKind::WithRef { slot } => Ok(stamp(Op {
            heading: op.heading.clone(),
            keys: None,
            kind: OpKind::WithRef { slot: *slot },
        })),
        OpKind::Let { value, body } => {
            let value = rewrite_op(value)?;
            let body = rewrite_op(body)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Let {
                    value: Box::new(value),
                    body: Box::new(body),
                },
            }))
        }
        OpKind::Project { input, keep } => {
            let input = rewrite_op(input)?;
            simplify_project(input, keep.clone())
        }
        OpKind::Restrict { input, pred } => {
            let input = rewrite_op(input)?;
            push_restrict(input, fold_bool(pred))
        }
        OpKind::Rename { input } => {
            let input = rewrite_op(input)?;
            Ok(merge_rename(op.heading.clone(), input))
        }
        OpKind::Join { left, right, on } => {
            let left = rewrite_op(left)?;
            let right = rewrite_op(right)?;
            Ok(fold_join(op.heading.clone(), left, right, on.clone()))
        }
        OpKind::Times { left, right } => {
            let left = rewrite_op(left)?;
            let right = rewrite_op(right)?;
            Ok(fold_times(op.heading.clone(), left, right))
        }
        OpKind::Union(left, right) => {
            let left = rewrite_op(left)?;
            let right = rewrite_op(right)?;
            Ok(fold_union(op.heading.clone(), left, right))
        }
        OpKind::Minus(left, right) => {
            let left = rewrite_op(left)?;
            let right = rewrite_op(right)?;
            Ok(fold_minus(op.heading.clone(), left, right))
        }
        OpKind::Intersect(left, right) => {
            let left = rewrite_op(left)?;
            let right = rewrite_op(right)?;
            Ok(fold_intersect(op.heading.clone(), left, right))
        }
        OpKind::Matching { left, right, on } => {
            let left = rewrite_op(left)?;
            let right = rewrite_op(right)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Matching {
                    left: Box::new(left),
                    right: Box::new(right),
                    on: on.clone(),
                },
            }))
        }
        OpKind::NotMatching { left, right, on } => {
            let left = rewrite_op(left)?;
            let right = rewrite_op(right)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::NotMatching {
                    left: Box::new(left),
                    right: Box::new(right),
                    on: on.clone(),
                },
            }))
        }
        OpKind::Extend { input, items } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Extend {
                    input: Box::new(input),
                    items: items.iter().map(fold_scalar).collect(),
                },
            }))
        }
        OpKind::Summarize { input, group, aggs } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Summarize {
                    input: Box::new(input),
                    group: group.clone(),
                    aggs: aggs
                        .iter()
                        .map(|agg| BoundAgg {
                            func: agg.func,
                            arg: agg.arg.as_ref().map(fold_scalar),
                        })
                        .collect(),
                },
            }))
        }
        OpKind::Group { input, cols } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Group {
                    input: Box::new(input),
                    cols: cols.clone(),
                },
            }))
        }
        OpKind::TClose { input, from, to } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::TClose {
                    input: Box::new(input),
                    from: *from,
                    to: *to,
                },
            }))
        }
        OpKind::Top {
            input,
            from,
            to,
            by,
            ord,
        } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Top {
                    input: Box::new(input),
                    from: fold_scalar(from),
                    to: fold_scalar(to),
                    by: by.clone(),
                    ord: *ord,
                },
            }))
        }
        OpKind::Ungroup { input, attr } => {
            let input = rewrite_op(input)?;
            let built = Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Ungroup {
                    input: Box::new(input),
                    attr: *attr,
                },
            };
            if let Some(joined) = super::image::ungroup_image(&built)? {
                return rewrite_op(&joined);
            }
            Ok(stamp(built))
        }
        OpKind::Wrap { input, cols } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Wrap {
                    input: Box::new(input),
                    cols: cols.clone(),
                },
            }))
        }
        OpKind::Unwrap { input, attr } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Unwrap {
                    input: Box::new(input),
                    attr: *attr,
                },
            }))
        }
        OpKind::DeltaInsert { rel, input } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::DeltaInsert {
                    rel: *rel,
                    input: Box::new(input),
                },
            }))
        }
        OpKind::DeltaUnion { rel, input } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::DeltaUnion {
                    rel: *rel,
                    input: Box::new(input),
                },
            }))
        }
        OpKind::DeltaMinus { rel, input } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::DeltaMinus {
                    rel: *rel,
                    input: Box::new(input),
                },
            }))
        }
        OpKind::DeltaDelete { rel, pred } => Ok(stamp(Op {
            heading: op.heading.clone(),
            keys: None,
            kind: OpKind::DeltaDelete {
                rel: *rel,
                pred: fold_bool(pred),
            },
        })),
        OpKind::DeltaUpdate { rel, pred, sets } => Ok(stamp(Op {
            heading: op.heading.clone(),
            keys: None,
            kind: OpKind::DeltaUpdate {
                rel: *rel,
                pred: fold_bool(pred),
                sets: sets
                    .iter()
                    .map(|(ord, scalar)| (*ord, fold_scalar(scalar)))
                    .collect(),
            },
        })),
        OpKind::Replace { rel, input } => {
            let input = rewrite_op(input)?;
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::Replace {
                    rel: *rel,
                    input: Box::new(input),
                },
            }))
        }
        OpKind::MultiWrite { arms } => {
            let mut rewritten = Vec::with_capacity(arms.len());
            for arm in arms {
                rewritten.push(rewrite_op(arm)?);
            }
            Ok(stamp(Op {
                heading: op.heading.clone(),
                keys: None,
                kind: OpKind::MultiWrite { arms: rewritten },
            }))
        }
    }
}

fn stamp(mut op: Op) -> Op {
    if !matches!(op.kind, OpKind::Get { .. }) {
        op.keys = infer_op(&op);
    }
    op
}

fn simplify_project(mut input: Op, mut keep: Vec<u16>) -> Result<Op> {
    loop {
        match input.kind {
            OpKind::Project {
                input: inner,
                keep: inner_keep,
            } => {
                keep = remap_keep(&keep, &inner_keep)?;
                input = *inner;
            }
            OpKind::Extend {
                input: child,
                items,
            } if keep
                .iter()
                .all(|ord| usize::from(*ord) < child.heading.len())
                && items.iter().all(|item| !scalar_can_fail(item)) =>
            {
                input = *child;
            }
            _ => break,
        }
    }
    if matches!(input.kind, OpKind::Join { .. }) && key_survives(&input.keys, &keep) {
        let saved = input.clone();
        if let Some(op) = push_under_join(input, &keep)? {
            return Ok(op);
        }
        return project_with(saved, keep);
    }
    project_with(input, keep)
}

fn remap_keep(outer: &[u16], inner: &[u16]) -> Result<Vec<u16>> {
    let mut mapped = Vec::with_capacity(outer.len());
    for ord in outer {
        let Some(src) = inner.get(usize::from(*ord)).copied() else {
            return Err(internal("project ordinal"));
        };
        mapped.push(src);
    }
    Ok(mapped)
}

fn project_with(input: Op, keep: Vec<u16>) -> Result<Op> {
    if is_identity(&input.heading, &keep) {
        return Ok(input);
    }
    let heading = project_heading(&input.heading, &keep)?;
    Ok(stamp(Op {
        heading,
        keys: None,
        kind: OpKind::Project {
            input: Box::new(input),
            keep,
        },
    }))
}

fn push_under_join(join: Op, keep: &[u16]) -> Result<Option<Op>> {
    let Op {
        heading: old_heading,
        kind,
        ..
    } = join;
    let OpKind::Join { left, right, on } = kind else {
        return Ok(None);
    };
    let left_width = left.heading.len();
    let mut left_need = vec![false; left_width];
    let mut right_need = vec![false; right.heading.len()];
    for (left_ord, right_ord) in &on {
        if let Some(flag) = left_need.get_mut(usize::from(*left_ord)) {
            *flag = true;
        }
        if let Some(flag) = right_need.get_mut(usize::from(*right_ord)) {
            *flag = true;
        }
    }
    let right_only = right_only_ords(&right.heading, &on);
    for ord in keep {
        let position = usize::from(*ord);
        if position < left_width {
            if let Some(flag) = left_need.get_mut(position) {
                *flag = true;
            }
        } else {
            let Some(right_ord) = right_only.get(position - left_width).copied() else {
                return Ok(None);
            };
            if let Some(flag) = right_need.get_mut(usize::from(right_ord)) {
                *flag = true;
            }
        }
    }
    let Some(left_keep) = flag_indexes(&left_need) else {
        return Ok(None);
    };
    let Some(right_keep) = flag_indexes(&right_need) else {
        return Ok(None);
    };
    let left = project_with(*left, left_keep)?;
    let right = project_with(*right, right_keep)?;
    let on = natural_on(&left.heading, &right.heading);
    let heading = join_heading(&left.heading, &right.heading)?;
    let joined = stamp(Op {
        heading: heading.clone(),
        keys: None,
        kind: OpKind::Join {
            left: Box::new(left),
            right: Box::new(right),
            on,
        },
    });
    let Some(new_keep) = map_keep(&old_heading, &joined.heading, keep) else {
        return Ok(None);
    };
    Ok(Some(project_with(joined, new_keep)?))
}

fn flag_indexes(flags: &[bool]) -> Option<Vec<u16>> {
    let mut keep = Vec::new();
    for (index, flag) in flags.iter().enumerate() {
        if *flag {
            keep.push(u16::try_from(index).ok()?);
        }
    }
    Some(keep)
}

fn map_keep(from: &Heading, to: &Heading, keep: &[u16]) -> Option<Vec<u16>> {
    let mut mapped = Vec::with_capacity(keep.len());
    for ord in keep {
        let attr = from.attrs().get(usize::from(*ord))?;
        mapped.push(to.get(&attr.name)?.ordinal);
    }
    Some(mapped)
}

fn natural_on(left: &Heading, right: &Heading) -> Vec<(u16, u16)> {
    let mut on = Vec::new();
    for attr in left.attrs() {
        if let Some(other) = right.get(&attr.name) {
            on.push((attr.ordinal, other.ordinal));
        }
    }
    on
}

fn join_heading(left: &Heading, right: &Heading) -> Result<Heading> {
    let mut attrs = Vec::new();
    for attr in left.attrs() {
        attrs.push((attr.name.clone(), attr.ty.clone()));
    }
    for attr in right.attrs() {
        if left.get(&attr.name).is_none() {
            attrs.push((attr.name.clone(), attr.ty.clone()));
        }
    }
    Heading::try_new(attrs).map_err(|_| internal("join heading"))
}

fn project_heading(heading: &Heading, keep: &[u16]) -> Result<Heading> {
    let mut attrs = Vec::with_capacity(keep.len());
    for ord in keep {
        let Some(attr) = heading.attrs().get(usize::from(*ord)) else {
            return Err(internal("project ordinal"));
        };
        attrs.push((attr.name.clone(), attr.ty.clone()));
    }
    Heading::try_new(attrs).map_err(|_| internal("project heading"))
}

fn merge_rename(heading: Heading, input: Op) -> Op {
    match input.kind {
        OpKind::Rename { input: inner } => merge_rename(heading, *inner),
        _ if same_order(&heading, &input.heading) => input,
        _ => stamp(Op {
            heading,
            keys: None,
            kind: OpKind::Rename {
                input: Box::new(input),
            },
        }),
    }
}

fn fold_join(heading: Heading, left: Op, right: Op, on: Vec<(u16, u16)>) -> Op {
    if is_dee(&right) && on.is_empty() && same_order(&left.heading, &heading) {
        return left;
    }
    if is_dee(&left) && on.is_empty() && same_order(&right.heading, &heading) {
        return right;
    }
    if is_empty(&right) && !rel_can_fail(&left) {
        return empty_of(heading);
    }
    if is_empty(&left) && !rel_can_fail(&right) {
        return empty_of(heading);
    }
    stamp(Op {
        heading,
        keys: None,
        kind: OpKind::Join {
            left: Box::new(left),
            right: Box::new(right),
            on,
        },
    })
}

fn fold_times(heading: Heading, left: Op, right: Op) -> Op {
    if is_dee(&right) && same_order(&left.heading, &heading) {
        return left;
    }
    if is_dee(&left) && same_order(&right.heading, &heading) {
        return right;
    }
    if (is_empty(&left) || is_empty(&right)) && !rel_can_fail(&left) && !rel_can_fail(&right) {
        return empty_of(heading);
    }
    stamp(Op {
        heading,
        keys: None,
        kind: OpKind::Times {
            left: Box::new(left),
            right: Box::new(right),
        },
    })
}

fn fold_union(heading: Heading, left: Op, right: Op) -> Op {
    if is_empty(&right) && !rel_can_fail(&right) && same_order(&left.heading, &heading) {
        return left;
    }
    if is_empty(&left) && !rel_can_fail(&left) && same_order(&right.heading, &heading) {
        return right;
    }
    stamp(Op {
        heading,
        keys: None,
        kind: OpKind::Union(Box::new(left), Box::new(right)),
    })
}

fn fold_minus(heading: Heading, left: Op, right: Op) -> Op {
    if left == right && !rel_can_fail(&left) {
        return empty_of(heading);
    }
    if is_empty(&right) && !rel_can_fail(&right) && same_order(&left.heading, &heading) {
        return left;
    }
    if is_empty(&left) && !rel_can_fail(&left) && !rel_can_fail(&right) {
        return empty_of(heading);
    }
    stamp(Op {
        heading,
        keys: None,
        kind: OpKind::Minus(Box::new(left), Box::new(right)),
    })
}

fn fold_intersect(heading: Heading, left: Op, right: Op) -> Op {
    if (is_empty(&left) || is_empty(&right)) && !rel_can_fail(&left) && !rel_can_fail(&right) {
        return empty_of(heading);
    }
    stamp(Op {
        heading,
        keys: None,
        kind: OpKind::Intersect(Box::new(left), Box::new(right)),
    })
}

fn push_restrict(input: Op, pred: BoundBool) -> Result<Op> {
    if matches!(pred, BoundBool::Lit(true)) {
        return Ok(input);
    }
    if matches!(pred, BoundBool::Lit(false)) && !rel_can_fail(&input) {
        return Ok(empty_of(input.heading.clone()));
    }
    let heading = input.heading.clone();
    let keys = input.keys.clone();
    match input.kind {
        OpKind::Project { input, keep } => {
            if let Some(pred) = remap_bool(&pred, &|ord| keep.get(usize::from(ord)).copied()) {
                let restricted = restrict_op(*input, pred);
                return project_with(restricted, keep);
            }
            Ok(restrict_op(
                Op {
                    heading,
                    keys,
                    kind: OpKind::Project { input, keep },
                },
                pred,
            ))
        }
        OpKind::Rename { input } => {
            let restricted = restrict_op(*input, pred);
            Ok(stamp(Op {
                heading,
                keys: None,
                kind: OpKind::Rename {
                    input: Box::new(restricted),
                },
            }))
        }
        OpKind::Extend { input, items } => {
            let width = input.heading.len();
            if ords_of(&pred).is_some_and(|ords| ords.iter().all(|ord| usize::from(*ord) < width)) {
                let restricted = restrict_op(*input, pred);
                return Ok(stamp(Op {
                    heading,
                    keys: None,
                    kind: OpKind::Extend {
                        input: Box::new(restricted),
                        items,
                    },
                }));
            }
            Ok(restrict_op(
                Op {
                    heading,
                    keys,
                    kind: OpKind::Extend { input, items },
                },
                pred,
            ))
        }
        OpKind::Union(left, right) => {
            let left = restrict_op(*left, pred.clone());
            let right = restrict_op(*right, pred);
            Ok(stamp(Op {
                heading,
                keys: None,
                kind: OpKind::Union(Box::new(left), Box::new(right)),
            }))
        }
        OpKind::Minus(left, right) => {
            let left = restrict_op(*left, pred);
            Ok(stamp(Op {
                heading,
                keys: None,
                kind: OpKind::Minus(Box::new(left), right),
            }))
        }
        OpKind::Join { left, right, on } => Ok(push_join(heading, keys, left, right, on, pred)),
        kind => Ok(restrict_op(
            Op {
                heading,
                keys,
                kind,
            },
            pred,
        )),
    }
}

fn push_join(
    heading: Heading,
    keys: Option<Vec<Vec<u16>>>,
    left: Box<Op>,
    right: Box<Op>,
    on: Vec<(u16, u16)>,
    pred: BoundBool,
) -> Op {
    let left_width = left.heading.len();
    let right_only = right_only_ords(&right.heading, &on);
    let mut left_preds = Vec::new();
    let mut right_preds = Vec::new();
    let mut residual = Vec::new();
    for conjunct in conjuncts(&pred) {
        let Some(ords) = ords_of(&conjunct) else {
            residual.push(conjunct);
            continue;
        };
        if ords.iter().all(|ord| usize::from(*ord) < left_width) {
            left_preds.push(conjunct);
        } else if ords
            .iter()
            .all(|ord| right_ordinal(*ord, left_width, &on, &right_only).is_some())
        {
            let Some(mapped) = remap_bool(&conjunct, &|ord| {
                right_ordinal(ord, left_width, &on, &right_only)
            }) else {
                residual.push(conjunct);
                continue;
            };
            right_preds.push(mapped);
        } else {
            residual.push(conjunct);
        }
    }
    if left_preds.is_empty() && right_preds.is_empty() {
        return restrict_op(
            Op {
                heading,
                keys,
                kind: OpKind::Join { left, right, on },
            },
            pred,
        );
    }
    let left = apply_preds(*left, left_preds);
    let right = apply_preds(*right, right_preds);
    let joined = stamp(Op {
        heading,
        keys: None,
        kind: OpKind::Join {
            left: Box::new(left),
            right: Box::new(right),
            on,
        },
    });
    match and_all(residual) {
        Some(pred) => restrict_op(joined, pred),
        None => joined,
    }
}

fn apply_preds(input: Op, preds: Vec<BoundBool>) -> Op {
    match and_all(preds) {
        Some(pred) => restrict_op(input, pred),
        None => input,
    }
}

fn conjuncts(pred: &BoundBool) -> Vec<BoundBool> {
    match pred {
        BoundBool::And(left, right) => {
            let mut out = conjuncts(left);
            out.extend(conjuncts(right));
            out
        }
        other => vec![other.clone()],
    }
}

fn and_all(preds: Vec<BoundBool>) -> Option<BoundBool> {
    let mut preds = preds.into_iter();
    let mut acc = preds.next()?;
    for pred in preds {
        acc = BoundBool::And(Box::new(acc), Box::new(pred));
    }
    Some(acc)
}

fn right_only_ords(right: &Heading, on: &[(u16, u16)]) -> Vec<u16> {
    let shared: BTreeSet<u16> = on.iter().map(|(_, ord)| *ord).collect();
    right
        .attrs()
        .iter()
        .map(|attr| attr.ordinal)
        .filter(|ord| !shared.contains(ord))
        .collect()
}

fn right_ordinal(
    ord: u16,
    left_width: usize,
    on: &[(u16, u16)],
    right_only: &[u16],
) -> Option<u16> {
    let position = usize::from(ord);
    if position < left_width {
        on.iter()
            .find(|(left, _)| usize::from(*left) == position)
            .map(|(_, right)| *right)
    } else {
        right_only.get(position - left_width).copied()
    }
}

fn restrict_op(input: Op, pred: BoundBool) -> Op {
    if matches!(pred, BoundBool::Lit(true)) {
        return input;
    }
    if matches!(pred, BoundBool::Lit(false)) && !rel_can_fail(&input) {
        return empty_of(input.heading.clone());
    }
    let heading = input.heading.clone();
    stamp(Op {
        heading,
        keys: None,
        kind: OpKind::Restrict {
            input: Box::new(input),
            pred,
        },
    })
}

fn empty_of(heading: Heading) -> Op {
    if heading.is_empty() {
        stamp(Op {
            heading,
            keys: None,
            kind: OpKind::Dum,
        })
    } else {
        stamp(Op {
            heading,
            keys: None,
            kind: OpKind::Literal { rows: Vec::new() },
        })
    }
}

fn is_dee(op: &Op) -> bool {
    matches!(op.kind, OpKind::Dee)
}

fn is_empty(op: &Op) -> bool {
    match &op.kind {
        OpKind::Dum => true,
        OpKind::Literal { rows } => rows.is_empty(),
        _ => false,
    }
}

fn is_identity(heading: &Heading, keep: &[u16]) -> bool {
    keep.len() == heading.len()
        && keep
            .iter()
            .enumerate()
            .all(|(index, ord)| usize::from(*ord) == index)
}

fn same_order(left: &Heading, right: &Heading) -> bool {
    left.len() == right.len()
        && left
            .attrs()
            .iter()
            .zip(right.attrs())
            .all(|(left, right)| left.name == right.name && left.ty == right.ty)
}

fn key_survives(keys: &Option<Vec<Vec<u16>>>, keep: &[u16]) -> bool {
    let Some(keys) = keys else {
        return false;
    };
    keys.iter()
        .any(|key| key.iter().all(|ord| keep.contains(ord)))
}

fn fold_scalar(expr: &BoundScalar) -> BoundScalar {
    match expr {
        BoundScalar::Attr(_) | BoundScalar::Lit(_) | BoundScalar::Param(_) => expr.clone(),
        BoundScalar::Selector { type_id, arg } => BoundScalar::Selector {
            type_id: *type_id,
            arg: Box::new(fold_scalar(arg)),
        },
        BoundScalar::The(arg) => BoundScalar::The(Box::new(fold_scalar(arg))),
        BoundScalar::Cast { ty, arg } => BoundScalar::Cast {
            ty: ty.clone(),
            arg: Box::new(fold_scalar(arg)),
        },
        BoundScalar::Unary(op, arg) => fold_neg(*op, fold_scalar(arg)),
        BoundScalar::Binary(op, left, right) => {
            let left = fold_scalar(left);
            let right = fold_scalar(right);
            if let (BoundScalar::Lit(left_value), BoundScalar::Lit(right_value)) = (&left, &right)
                && let Some(value) = fold_arith(*op, left_value, right_value)
            {
                return BoundScalar::Lit(value);
            }
            BoundScalar::Binary(*op, Box::new(left), Box::new(right))
        }
        BoundScalar::If(cond, then_arm, else_arm) => {
            let cond = fold_bool(cond);
            match cond {
                BoundBool::Lit(true) => fold_scalar(then_arm),
                BoundBool::Lit(false) => fold_scalar(else_arm),
                other => BoundScalar::If(
                    Box::new(other),
                    Box::new(fold_scalar(then_arm)),
                    Box::new(fold_scalar(else_arm)),
                ),
            }
        }
        BoundScalar::Construct {
            type_id,
            variant_ord,
            fields,
        } => BoundScalar::Construct {
            type_id: *type_id,
            variant_ord: *variant_ord,
            fields: fields.iter().map(fold_scalar).collect(),
        },
        BoundScalar::Case { scrutinee, arms } => BoundScalar::Case {
            scrutinee: Box::new(fold_scalar(scrutinee)),
            arms: arms.iter().map(fold_arm).collect(),
        },
        BoundScalar::Tuple { heading, fields } => BoundScalar::Tuple {
            heading: heading.clone(),
            fields: fields.iter().map(fold_scalar).collect(),
        },
        BoundScalar::Rel(bound) => BoundScalar::Rel(Box::new(fold_bound(bound))),
    }
}

fn fold_neg(op: UnaryOp, arg: BoundScalar) -> BoundScalar {
    let UnaryOp::Neg = op;
    if let BoundScalar::Lit(Value::Int(value)) = arg {
        if let Some(negated) = value.checked_neg() {
            return BoundScalar::Lit(Value::Int(negated));
        }
        return BoundScalar::Unary(op, Box::new(BoundScalar::Lit(Value::Int(value))));
    }
    BoundScalar::Unary(op, Box::new(arg))
}

fn fold_arith(op: BinOp, left: &Value, right: &Value) -> Option<Value> {
    match op {
        BinOp::Concat => match (left, right) {
            (Value::Text(left), Value::Text(right)) => {
                if left.len().saturating_add(right.len()) > MAX_TUPLE_BYTES {
                    None
                } else {
                    let mut text = String::with_capacity(left.len() + right.len());
                    text.push_str(left);
                    text.push_str(right);
                    Some(Value::Text(text))
                }
            }
            _ => None,
        },
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => match (left, right) {
            (Value::Int(left), Value::Int(right)) => int_arith(op, *left, *right).map(Value::Int),
            _ => None,
        },
    }
}

fn int_arith(op: BinOp, left: i64, right: i64) -> Option<i64> {
    match op {
        BinOp::Add => left.checked_add(right),
        BinOp::Sub => left.checked_sub(right),
        BinOp::Mul => left.checked_mul(right),
        BinOp::Div => {
            if right == 0 {
                None
            } else {
                left.checked_div(right)
            }
        }
        BinOp::Concat => None,
    }
}

fn fold_bool(pred: &BoundBool) -> BoundBool {
    match pred {
        BoundBool::Lit(value) => BoundBool::Lit(*value),
        BoundBool::Not(inner) => match fold_bool(inner) {
            BoundBool::Lit(value) => BoundBool::Lit(!value),
            BoundBool::Not(inner) => *inner,
            other => BoundBool::Not(Box::new(other)),
        },
        BoundBool::And(left, right) => {
            let left = fold_bool(left);
            if let BoundBool::Lit(false) = left {
                return BoundBool::Lit(false);
            }
            if let BoundBool::Lit(true) = left {
                return fold_bool(right);
            }
            let right = fold_bool(right);
            if let BoundBool::Lit(true) = right {
                return left;
            }
            if matches!(right, BoundBool::Lit(false)) && !bool_can_fail(&left) {
                return BoundBool::Lit(false);
            }
            BoundBool::And(Box::new(left), Box::new(right))
        }
        BoundBool::Or(left, right) => {
            let left = fold_bool(left);
            if let BoundBool::Lit(true) = left {
                return BoundBool::Lit(true);
            }
            if let BoundBool::Lit(false) = left {
                return fold_bool(right);
            }
            let right = fold_bool(right);
            if let BoundBool::Lit(false) = right {
                return left;
            }
            if matches!(right, BoundBool::Lit(true)) && !bool_can_fail(&left) {
                return BoundBool::Lit(true);
            }
            BoundBool::Or(Box::new(left), Box::new(right))
        }
        BoundBool::Cmp(left, op, right) => {
            let left = fold_scalar(left);
            let right = fold_scalar(right);
            if let (BoundScalar::Lit(left_value), BoundScalar::Lit(right_value)) = (&left, &right)
                && let Some(value) = fold_cmp(*op, left_value, right_value)
            {
                return BoundBool::Lit(value);
            }
            BoundBool::Cmp(left, *op, right)
        }
        BoundBool::RelCmp(left, op, right) => {
            let left = fold_bound(left);
            let right = fold_bound(right);
            if let Some(value) = relcmp_value(&left, *op, &right) {
                return BoundBool::Lit(value);
            }
            BoundBool::RelCmp(Box::new(left), *op, Box::new(right))
        }
        BoundBool::Exists(inner) => {
            let inner = fold_bound(inner);
            if let Some(value) = exists_value(&inner) {
                return BoundBool::Lit(value);
            }
            BoundBool::Exists(Box::new(inner))
        }
        BoundBool::Is {
            scrutinee,
            type_id,
            variant_ord,
        } => BoundBool::Is {
            scrutinee: fold_scalar(scrutinee),
            type_id: *type_id,
            variant_ord: *variant_ord,
        },
        BoundBool::StartsWith(left, right) => {
            let left = fold_scalar(left);
            let right = fold_scalar(right);
            if let (BoundScalar::Lit(left_value), BoundScalar::Lit(right_value)) = (&left, &right)
                && let Some(value) = fold_prefix(left_value, right_value)
            {
                return BoundBool::Lit(value);
            }
            let empty_prefix = matches!(&right, BoundScalar::Lit(Value::Text(prefix)) if prefix.is_empty())
                || matches!(&right, BoundScalar::Lit(Value::Bytes(prefix)) if prefix.is_empty());
            if empty_prefix && !scalar_can_fail(&left) {
                return BoundBool::Lit(true);
            }
            BoundBool::StartsWith(left, right)
        }
        BoundBool::Case { scrutinee, arms } => BoundBool::Case {
            scrutinee: fold_scalar(scrutinee),
            arms: arms.iter().map(fold_arm).collect(),
        },
    }
}

fn fold_prefix(value: &Value, prefix: &Value) -> Option<bool> {
    match (value, prefix) {
        (Value::Text(value), Value::Text(prefix)) => {
            Some(value.as_bytes().starts_with(prefix.as_bytes()))
        }
        (Value::Bytes(value), Value::Bytes(prefix)) => Some(value.starts_with(prefix)),
        _ => None,
    }
}

fn fold_arm(arm: &BoundCaseArm) -> BoundCaseArm {
    BoundCaseArm {
        pattern: arm.pattern.clone(),
        guard: arm.guard.as_ref().map(|guard| Box::new(fold_bool(guard))),
        body: match &arm.body {
            BoundCaseBody::Scalar(expr) => BoundCaseBody::Scalar(Box::new(fold_scalar(expr))),
            BoundCaseBody::Bool(expr) => BoundCaseBody::Bool(Box::new(fold_bool(expr))),
        },
    }
}

fn fold_bound(bound: &Bound) -> Bound {
    Bound {
        heading: bound.heading.clone(),
        keys: bound.keys.clone(),
        kind: fold_bound_kind(&bound.kind),
    }
}

fn fold_bound_kind(kind: &BoundKind) -> BoundKind {
    match kind {
        BoundKind::Get { rel } => BoundKind::Get { rel: *rel },
        BoundKind::Literal { rows } => BoundKind::Literal {
            rows: rows
                .iter()
                .map(|row| row.iter().map(fold_scalar).collect())
                .collect(),
        },
        BoundKind::Dee => BoundKind::Dee,
        BoundKind::Dum => BoundKind::Dum,
        BoundKind::Image => BoundKind::Image,
        BoundKind::WithRef { slot } => BoundKind::WithRef { slot: *slot },
        BoundKind::Let { value, body } => BoundKind::Let {
            value: Box::new(fold_bound(value)),
            body: Box::new(fold_bound(body)),
        },
        BoundKind::Project { input, keep } => BoundKind::Project {
            input: Box::new(fold_bound(input)),
            keep: keep.clone(),
        },
        BoundKind::Restrict { input, pred } => BoundKind::Restrict {
            input: Box::new(fold_bound(input)),
            pred: fold_bool(pred),
        },
        BoundKind::Rename { input } => BoundKind::Rename {
            input: Box::new(fold_bound(input)),
        },
        BoundKind::Join { left, right, on } => BoundKind::Join {
            left: Box::new(fold_bound(left)),
            right: Box::new(fold_bound(right)),
            on: on.clone(),
        },
        BoundKind::Times { left, right } => BoundKind::Times {
            left: Box::new(fold_bound(left)),
            right: Box::new(fold_bound(right)),
        },
        BoundKind::Union(left, right) => {
            BoundKind::Union(Box::new(fold_bound(left)), Box::new(fold_bound(right)))
        }
        BoundKind::Minus(left, right) => {
            BoundKind::Minus(Box::new(fold_bound(left)), Box::new(fold_bound(right)))
        }
        BoundKind::Intersect(left, right) => {
            BoundKind::Intersect(Box::new(fold_bound(left)), Box::new(fold_bound(right)))
        }
        BoundKind::Matching { left, right, on } => BoundKind::Matching {
            left: Box::new(fold_bound(left)),
            right: Box::new(fold_bound(right)),
            on: on.clone(),
        },
        BoundKind::NotMatching { left, right, on } => BoundKind::NotMatching {
            left: Box::new(fold_bound(left)),
            right: Box::new(fold_bound(right)),
            on: on.clone(),
        },
        BoundKind::Extend { input, items } => BoundKind::Extend {
            input: Box::new(fold_bound(input)),
            items: items.iter().map(fold_scalar).collect(),
        },
        BoundKind::Summarize { input, group, aggs } => BoundKind::Summarize {
            input: Box::new(fold_bound(input)),
            group: group.clone(),
            aggs: aggs
                .iter()
                .map(|agg| BoundAgg {
                    func: agg.func,
                    arg: agg.arg.as_ref().map(fold_scalar),
                })
                .collect(),
        },
        BoundKind::Group { input, cols } => BoundKind::Group {
            input: Box::new(fold_bound(input)),
            cols: cols.clone(),
        },
        BoundKind::TClose { input, from, to } => BoundKind::TClose {
            input: Box::new(fold_bound(input)),
            from: *from,
            to: *to,
        },
        BoundKind::Top {
            input,
            from,
            to,
            by,
            ord,
        } => BoundKind::Top {
            input: Box::new(fold_bound(input)),
            from: fold_scalar(from),
            to: fold_scalar(to),
            by: by.clone(),
            ord: *ord,
        },
        BoundKind::Ungroup { input, attr } => BoundKind::Ungroup {
            input: Box::new(fold_bound(input)),
            attr: *attr,
        },
        BoundKind::Wrap { input, cols } => BoundKind::Wrap {
            input: Box::new(fold_bound(input)),
            cols: cols.clone(),
        },
        BoundKind::Unwrap { input, attr } => BoundKind::Unwrap {
            input: Box::new(fold_bound(input)),
            attr: *attr,
        },
        BoundKind::Insert { rel, input } => BoundKind::Insert {
            rel: *rel,
            input: Box::new(fold_bound(input)),
        },
        BoundKind::Delete { rel, pred } => BoundKind::Delete {
            rel: *rel,
            pred: fold_bool(pred),
        },
        BoundKind::Update { rel, pred, sets } => BoundKind::Update {
            rel: *rel,
            pred: fold_bool(pred),
            sets: sets
                .iter()
                .map(|(ord, scalar)| (*ord, fold_scalar(scalar)))
                .collect(),
        },
        BoundKind::Assign { rel, input } => BoundKind::Assign {
            rel: *rel,
            input: Box::new(fold_bound(input)),
        },
        BoundKind::Writes { arms } => BoundKind::Writes {
            arms: arms.iter().map(fold_bound).collect(),
        },
    }
}

fn exists_value(bound: &Bound) -> Option<bool> {
    match &bound.kind {
        BoundKind::Dee => Some(true),
        BoundKind::Dum => Some(false),
        BoundKind::Literal { rows }
            if rows.iter().flatten().all(|scalar| !scalar_can_fail(scalar)) =>
        {
            Some(!rows.is_empty())
        }
        _ => None,
    }
}

fn relcmp_value(left: &Bound, op: RelCmpOp, right: &Bound) -> Option<bool> {
    let left = relation_of(left)?;
    let right = relation_of(right)?;
    if left.heading() != right.heading() {
        return None;
    }
    let equal = left == right;
    let subset = is_subset(&left, &right);
    let superset = is_subset(&right, &left);
    Some(match op {
        RelCmpOp::Eq => equal,
        RelCmpOp::Ne => !equal,
        RelCmpOp::SubsetEq => subset,
        RelCmpOp::Subset => subset && !equal,
        RelCmpOp::SupersetEq => superset,
        RelCmpOp::Superset => superset && !equal,
    })
}

fn relation_of(bound: &Bound) -> Option<RelationValue> {
    match &bound.kind {
        BoundKind::Dum => RelationValue::try_new(bound.heading.clone(), Vec::<Tuple>::new()).ok(),
        BoundKind::Dee => {
            RelationValue::try_new(Heading::empty(), [Tuple::new(Vec::<Value>::new())]).ok()
        }
        BoundKind::Literal { rows } => {
            let mut tuples = Vec::new();
            for row in rows {
                let mut values = Vec::new();
                for scalar in row {
                    let BoundScalar::Lit(value) = scalar else {
                        return None;
                    };
                    values.push(value.clone());
                }
                tuples.push(Tuple::new(values));
            }
            RelationValue::try_new(bound.heading.clone(), tuples).ok()
        }
        _ => None,
    }
}

fn is_subset(left: &RelationValue, right: &RelationValue) -> bool {
    let right = named_rows(right);
    named_rows(left).iter().all(|row| right.contains(row))
}

fn named_rows(rel: &RelationValue) -> BTreeSet<Vec<Value>> {
    let mut indexes: Vec<usize> = (0..rel.heading().len()).collect();
    indexes.sort_by(|&left, &right| {
        rel.heading().attrs()[left]
            .name
            .cmp(&rel.heading().attrs()[right].name)
    });
    rel.iter()
        .map(|tuple| {
            indexes
                .iter()
                .map(|&index| tuple.values()[index].clone())
                .collect()
        })
        .collect()
}

fn fold_cmp(op: CmpOp, left: &Value, right: &Value) -> Option<bool> {
    if !same_family(left, right) {
        return None;
    }
    if matches!(op, CmpOp::Eq) {
        return Some(left == right);
    }
    if matches!(op, CmpOp::Ne) {
        return Some(left != right);
    }
    let ord = match (left, right) {
        (Value::Bool(left), Value::Bool(right)) => left.cmp(right),
        (Value::Int(left), Value::Int(right)) => left.cmp(right),
        (Value::Text(left), Value::Text(right)) => left.cmp(right),
        (Value::Bytes(left), Value::Bytes(right)) => left.cmp(right),
        _ => return None,
    };
    Some(match op {
        CmpOp::Eq | CmpOp::Ne => return None,
        CmpOp::Lt => ord.is_lt(),
        CmpOp::Le => ord.is_le(),
        CmpOp::Gt => ord.is_gt(),
        CmpOp::Ge => ord.is_ge(),
    })
}

fn same_family(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Bool(_), Value::Bool(_))
        | (Value::Int(_), Value::Int(_))
        | (Value::Text(_), Value::Text(_))
        | (Value::Bytes(_), Value::Bytes(_)) => true,
        (
            Value::Dec {
                precision, scale, ..
            },
            Value::Dec {
                precision: right_precision,
                scale: right_scale,
                ..
            },
        ) => precision == right_precision && scale == right_scale,
        _ => false,
    }
}

fn ords_of(pred: &BoundBool) -> Option<Vec<u16>> {
    let mut ords = Vec::new();
    if collect_bool(pred, &mut ords) {
        Some(ords)
    } else {
        None
    }
}

fn collect_bool(pred: &BoundBool, ords: &mut Vec<u16>) -> bool {
    match pred {
        BoundBool::Lit(_) => true,
        BoundBool::Not(inner) => collect_bool(inner, ords),
        BoundBool::And(left, right) | BoundBool::Or(left, right) => {
            collect_bool(left, ords) && collect_bool(right, ords)
        }
        BoundBool::Cmp(left, _, right) | BoundBool::StartsWith(left, right) => {
            collect_scalar(left, ords) && collect_scalar(right, ords)
        }
        BoundBool::RelCmp(_, _, _) | BoundBool::Exists(_) => true,
        BoundBool::Is { scrutinee, .. } => collect_scalar(scrutinee, ords),
        BoundBool::Case { scrutinee, arms } => {
            collect_scalar(scrutinee, ords)
                && arms.iter().all(|arm| {
                    arm.guard
                        .as_ref()
                        .is_none_or(|guard| collect_bool(guard, ords))
                        && match &arm.body {
                            BoundCaseBody::Scalar(expr) => collect_scalar(expr, ords),
                            BoundCaseBody::Bool(expr) => collect_bool(expr, ords),
                        }
                })
        }
    }
}

fn collect_scalar(expr: &BoundScalar, ords: &mut Vec<u16>) -> bool {
    match expr {
        BoundScalar::Attr(AttrRef { input: 0, ordinal }) => {
            ords.push(*ordinal);
            true
        }
        BoundScalar::Attr(AttrRef { input: 1, .. })
        | BoundScalar::Lit(_)
        | BoundScalar::Param(_) => true,
        BoundScalar::Attr(_) => false,
        BoundScalar::Selector { arg, .. }
        | BoundScalar::The(arg)
        | BoundScalar::Cast { arg, .. } => collect_scalar(arg, ords),
        BoundScalar::Unary(_, arg) => collect_scalar(arg, ords),
        BoundScalar::Binary(_, left, right) => {
            collect_scalar(left, ords) && collect_scalar(right, ords)
        }
        BoundScalar::If(cond, then_arm, else_arm) => {
            collect_bool(cond, ords)
                && collect_scalar(then_arm, ords)
                && collect_scalar(else_arm, ords)
        }
        BoundScalar::Construct { fields, .. } => {
            fields.iter().all(|field| collect_scalar(field, ords))
        }
        BoundScalar::Case { scrutinee, arms } => {
            collect_scalar(scrutinee, ords)
                && arms.iter().all(|arm| {
                    arm.guard
                        .as_ref()
                        .is_none_or(|guard| collect_bool(guard, ords))
                        && match &arm.body {
                            BoundCaseBody::Scalar(expr) => collect_scalar(expr, ords),
                            BoundCaseBody::Bool(expr) => collect_bool(expr, ords),
                        }
                })
        }
        BoundScalar::Tuple { fields, .. } => fields.iter().all(|field| collect_scalar(field, ords)),
        BoundScalar::Rel(_) => true,
    }
}

fn remap_bool(pred: &BoundBool, map: &dyn Fn(u16) -> Option<u16>) -> Option<BoundBool> {
    Some(match pred {
        BoundBool::Lit(value) => BoundBool::Lit(*value),
        BoundBool::Not(inner) => BoundBool::Not(Box::new(remap_bool(inner, map)?)),
        BoundBool::And(left, right) => BoundBool::And(
            Box::new(remap_bool(left, map)?),
            Box::new(remap_bool(right, map)?),
        ),
        BoundBool::Or(left, right) => BoundBool::Or(
            Box::new(remap_bool(left, map)?),
            Box::new(remap_bool(right, map)?),
        ),
        BoundBool::Cmp(left, op, right) => {
            BoundBool::Cmp(remap_scalar(left, map)?, *op, remap_scalar(right, map)?)
        }
        BoundBool::StartsWith(left, right) => {
            BoundBool::StartsWith(remap_scalar(left, map)?, remap_scalar(right, map)?)
        }
        BoundBool::RelCmp(left, op, right) => BoundBool::RelCmp(left.clone(), *op, right.clone()),
        BoundBool::Exists(inner) => BoundBool::Exists(inner.clone()),
        BoundBool::Is {
            scrutinee,
            type_id,
            variant_ord,
        } => BoundBool::Is {
            scrutinee: remap_scalar(scrutinee, map)?,
            type_id: *type_id,
            variant_ord: *variant_ord,
        },
        BoundBool::Case { scrutinee, arms } => BoundBool::Case {
            scrutinee: remap_scalar(scrutinee, map)?,
            arms: arms
                .iter()
                .map(|arm| remap_arm(arm, map))
                .collect::<Option<Vec<_>>>()?,
        },
    })
}

fn remap_arm(arm: &BoundCaseArm, map: &dyn Fn(u16) -> Option<u16>) -> Option<BoundCaseArm> {
    Some(BoundCaseArm {
        pattern: arm.pattern.clone(),
        guard: match &arm.guard {
            Some(guard) => Some(Box::new(remap_bool(guard, map)?)),
            None => None,
        },
        body: match &arm.body {
            BoundCaseBody::Scalar(expr) => {
                BoundCaseBody::Scalar(Box::new(remap_scalar(expr, map)?))
            }
            BoundCaseBody::Bool(expr) => BoundCaseBody::Bool(Box::new(remap_bool(expr, map)?)),
        },
    })
}

fn remap_scalar(expr: &BoundScalar, map: &dyn Fn(u16) -> Option<u16>) -> Option<BoundScalar> {
    Some(match expr {
        BoundScalar::Attr(AttrRef { input: 0, ordinal }) => BoundScalar::Attr(AttrRef {
            input: 0,
            ordinal: map(*ordinal)?,
        }),
        BoundScalar::Attr(_) | BoundScalar::Lit(_) | BoundScalar::Param(_) => expr.clone(),
        BoundScalar::Selector { type_id, arg } => BoundScalar::Selector {
            type_id: *type_id,
            arg: Box::new(remap_scalar(arg, map)?),
        },
        BoundScalar::The(arg) => BoundScalar::The(Box::new(remap_scalar(arg, map)?)),
        BoundScalar::Cast { ty, arg } => BoundScalar::Cast {
            ty: ty.clone(),
            arg: Box::new(remap_scalar(arg, map)?),
        },
        BoundScalar::Unary(op, arg) => BoundScalar::Unary(*op, Box::new(remap_scalar(arg, map)?)),
        BoundScalar::Binary(op, left, right) => BoundScalar::Binary(
            *op,
            Box::new(remap_scalar(left, map)?),
            Box::new(remap_scalar(right, map)?),
        ),
        BoundScalar::If(cond, then_arm, else_arm) => BoundScalar::If(
            Box::new(remap_bool(cond, map)?),
            Box::new(remap_scalar(then_arm, map)?),
            Box::new(remap_scalar(else_arm, map)?),
        ),
        BoundScalar::Construct {
            type_id,
            variant_ord,
            fields,
        } => BoundScalar::Construct {
            type_id: *type_id,
            variant_ord: *variant_ord,
            fields: fields
                .iter()
                .map(|field| remap_scalar(field, map))
                .collect::<Option<Vec<_>>>()?,
        },
        BoundScalar::Case { scrutinee, arms } => BoundScalar::Case {
            scrutinee: Box::new(remap_scalar(scrutinee, map)?),
            arms: arms
                .iter()
                .map(|arm| remap_arm(arm, map))
                .collect::<Option<Vec<_>>>()?,
        },
        BoundScalar::Tuple { heading, fields } => BoundScalar::Tuple {
            heading: heading.clone(),
            fields: fields
                .iter()
                .map(|field| remap_scalar(field, map))
                .collect::<Option<Vec<_>>>()?,
        },
        BoundScalar::Rel(bound) => BoundScalar::Rel(bound.clone()),
    })
}

fn scalar_can_fail(expr: &BoundScalar) -> bool {
    match expr {
        BoundScalar::Attr(_) | BoundScalar::Lit(_) | BoundScalar::Param(_) => false,
        BoundScalar::Selector { .. }
        | BoundScalar::The(_)
        | BoundScalar::Cast { .. }
        | BoundScalar::Construct { .. }
        | BoundScalar::Binary(_, _, _) => true,
        BoundScalar::Unary(_, arg) => scalar_can_fail(arg) || !safe_neg(arg),
        BoundScalar::If(cond, then_arm, else_arm) => {
            bool_can_fail(cond)
                || match cond.as_ref() {
                    BoundBool::Lit(true) => scalar_can_fail(then_arm),
                    BoundBool::Lit(false) => scalar_can_fail(else_arm),
                    _ => scalar_can_fail(then_arm) || scalar_can_fail(else_arm),
                }
        }
        BoundScalar::Case { scrutinee, arms } => {
            scalar_can_fail(scrutinee) || arms.iter().any(arm_can_fail)
        }
        BoundScalar::Tuple { fields, .. } => fields.iter().any(scalar_can_fail),
        BoundScalar::Rel(bound) => bound_can_fail(bound),
    }
}

fn safe_neg(expr: &BoundScalar) -> bool {
    match expr {
        BoundScalar::Lit(Value::Int(value)) => value.checked_neg().is_some(),
        BoundScalar::Lit(Value::Dec { minor, .. }) => minor.checked_neg().is_some(),
        _ => false,
    }
}

fn arm_can_fail(arm: &BoundCaseArm) -> bool {
    arm.guard.as_ref().is_some_and(|guard| bool_can_fail(guard))
        || match &arm.body {
            BoundCaseBody::Scalar(expr) => scalar_can_fail(expr),
            BoundCaseBody::Bool(expr) => bool_can_fail(expr),
        }
}

fn bool_can_fail(pred: &BoundBool) -> bool {
    match pred {
        BoundBool::Lit(_) => false,
        BoundBool::Not(inner) => bool_can_fail(inner),
        BoundBool::And(left, right) => match left.as_ref() {
            BoundBool::Lit(false) => false,
            BoundBool::Lit(true) => bool_can_fail(right),
            _ => bool_can_fail(left) || bool_can_fail(right),
        },
        BoundBool::Or(left, right) => match left.as_ref() {
            BoundBool::Lit(true) => false,
            BoundBool::Lit(false) => bool_can_fail(right),
            _ => bool_can_fail(left) || bool_can_fail(right),
        },
        BoundBool::Cmp(left, _, right) | BoundBool::StartsWith(left, right) => {
            scalar_can_fail(left) || scalar_can_fail(right)
        }
        BoundBool::RelCmp(left, _, right) => bound_can_fail(left) || bound_can_fail(right),
        BoundBool::Exists(inner) => bound_can_fail(inner),
        BoundBool::Is { scrutinee, .. } => scalar_can_fail(scrutinee),
        BoundBool::Case { scrutinee, arms } => {
            scalar_can_fail(scrutinee) || arms.iter().any(arm_can_fail)
        }
    }
}

fn bound_can_fail(bound: &Bound) -> bool {
    match &bound.kind {
        BoundKind::Get { .. }
        | BoundKind::Dee
        | BoundKind::Dum
        | BoundKind::Image
        | BoundKind::WithRef { .. } => false,
        BoundKind::Literal { rows } => rows.iter().flatten().any(scalar_can_fail),
        BoundKind::Let { value, body } => bound_can_fail(value) || bound_can_fail(body),
        BoundKind::Project { input, .. }
        | BoundKind::Rename { input }
        | BoundKind::Group { input, .. }
        | BoundKind::TClose { input, .. }
        | BoundKind::Wrap { input, .. } => bound_can_fail(input),
        BoundKind::Top {
            input, from, to, ..
        } => bound_can_fail(input) || scalar_can_fail(from) || scalar_can_fail(to),
        BoundKind::Ungroup { .. } | BoundKind::Unwrap { .. } => true,
        BoundKind::Restrict { input, pred } => bound_can_fail(input) || bool_can_fail(pred),
        BoundKind::Extend { input, items } => {
            bound_can_fail(input) || items.iter().any(scalar_can_fail)
        }
        BoundKind::Summarize { input, aggs, .. } => {
            bound_can_fail(input)
                || aggs
                    .iter()
                    .any(|agg| agg.arg.as_ref().is_some_and(scalar_can_fail))
        }
        BoundKind::Join { left, right, .. }
        | BoundKind::Times { left, right }
        | BoundKind::Matching { left, right, .. }
        | BoundKind::NotMatching { left, right, .. } => {
            bound_can_fail(left) || bound_can_fail(right)
        }
        BoundKind::Union(left, right)
        | BoundKind::Minus(left, right)
        | BoundKind::Intersect(left, right) => bound_can_fail(left) || bound_can_fail(right),
        BoundKind::Insert { input, .. } | BoundKind::Assign { input, .. } => bound_can_fail(input),
        BoundKind::Delete { pred, .. } => bool_can_fail(pred),
        BoundKind::Update { pred, sets, .. } => {
            bool_can_fail(pred) || sets.iter().any(|(_, scalar)| scalar_can_fail(scalar))
        }
        BoundKind::Writes { arms } => arms.iter().any(bound_can_fail),
    }
}

fn rel_can_fail(op: &Op) -> bool {
    match &op.kind {
        OpKind::Get { .. } | OpKind::Dee | OpKind::Dum | OpKind::WithRef { .. } => false,
        OpKind::Literal { rows } => rows.iter().flatten().any(scalar_can_fail),
        OpKind::Let { value, body } => rel_can_fail(value) || rel_can_fail(body),
        OpKind::Project { input, .. }
        | OpKind::Rename { input }
        | OpKind::Group { input, .. }
        | OpKind::TClose { input, .. }
        | OpKind::Wrap { input, .. } => rel_can_fail(input),
        OpKind::Top {
            input, from, to, ..
        } => rel_can_fail(input) || scalar_can_fail(from) || scalar_can_fail(to),
        OpKind::Ungroup { .. } | OpKind::Unwrap { .. } => true,
        OpKind::Restrict { input, pred } => rel_can_fail(input) || bool_can_fail(pred),
        OpKind::Extend { input, items } => rel_can_fail(input) || items.iter().any(scalar_can_fail),
        OpKind::Summarize { input, aggs, .. } => {
            rel_can_fail(input)
                || aggs
                    .iter()
                    .any(|agg| agg.arg.as_ref().is_some_and(scalar_can_fail))
        }
        OpKind::Join { left, right, .. }
        | OpKind::Times { left, right }
        | OpKind::Matching { left, right, .. }
        | OpKind::NotMatching { left, right, .. } => rel_can_fail(left) || rel_can_fail(right),
        OpKind::Union(left, right)
        | OpKind::Minus(left, right)
        | OpKind::Intersect(left, right) => rel_can_fail(left) || rel_can_fail(right),
        OpKind::DeltaInsert { input, .. }
        | OpKind::DeltaUnion { input, .. }
        | OpKind::DeltaMinus { input, .. }
        | OpKind::Replace { input, .. } => rel_can_fail(input),
        OpKind::DeltaDelete { pred, .. } => bool_can_fail(pred),
        OpKind::DeltaUpdate { pred, sets, .. } => {
            bool_can_fail(pred) || sets.iter().any(|(_, scalar)| scalar_can_fail(scalar))
        }
        OpKind::MultiWrite { arms } => arms.iter().any(rel_can_fail),
    }
}

fn too_many_nodes() -> Error {
    Error::new(
        ErrorKind::Limits(LimitKind::PlanNodes),
        format!("plan has more than {MAX_PLAN_NODES} nodes"),
    )
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

#[cfg(test)]
mod tests {
    use super::rewrite;
    use crate::ast::{BinOp, BoolExpr, CmpOp, ScalarExpr};
    use crate::builder::{attr, dee, dum, lit_int, rel};
    use crate::error::{ErrorKind, LimitKind};
    use crate::limits::MAX_PLAN_NODES;
    use crate::logical::bind::bind_query;
    use crate::logical::lower::lower;
    use crate::logical::{
        BoundBool, BoundScalar, CatalogSnapshot, Op, OpKind, RelId, RelKind, StoredRel,
    };
    use crate::value::{Heading, Ident, TypeRef, Value};

    fn id(name: &str) -> Ident {
        Ident::new(name).expect(name)
    }

    fn ints(names: &[&str]) -> Heading {
        Heading::try_new(
            names
                .iter()
                .map(|name| (id(name), TypeRef::named(Ident::builtin("Int"))))
                .collect(),
        )
        .expect("heading")
    }

    fn base(snap: &mut CatalogSnapshot, name: &str, heading: Heading, keys: &[&[u16]]) {
        let offset = u32::try_from(snap.rels.len()).expect("rel id");
        snap.rels.insert(
            id(name),
            StoredRel {
                id: RelId(15 + offset),
                heading,
                kind: RelKind::Base,
                view: None,
                keys: keys.iter().map(|key| key.to_vec()).collect(),
            },
        );
    }

    fn plan(snap: &mut CatalogSnapshot, query: crate::builder::RelBuilder) -> Op {
        let bound = bind_query(snap, &query.finish().expect("query")).expect("bind");
        lower(&bound).expect("lower")
    }

    fn eq_attr(name: &str, value: i64) -> BoolExpr {
        attr(name).expect(name).eq(lit_int(value))
    }

    fn div(left: i64, right: i64) -> ScalarExpr {
        ScalarExpr::Binary {
            op: BinOp::Div,
            left: Box::new(lit_int(left)),
            right: Box::new(lit_int(right)),
        }
    }

    fn has_div(op: &Op) -> bool {
        match &op.kind {
            OpKind::Extend { input, items } => items.iter().any(scalar_div) || has_div(input),
            OpKind::Restrict { input, pred } => bool_div(pred) || has_div(input),
            OpKind::Project { input, .. }
            | OpKind::Rename { input }
            | OpKind::Summarize { input, .. }
            | OpKind::Group { input, .. }
            | OpKind::TClose { input, .. }
            | OpKind::Ungroup { input, .. }
            | OpKind::Wrap { input, .. }
            | OpKind::Unwrap { input, .. } => has_div(input),
            OpKind::Top {
                input, from, to, ..
            } => has_div(input) || scalar_div(from) || scalar_div(to),
            OpKind::Join { left, right, .. }
            | OpKind::Times { left, right }
            | OpKind::Matching { left, right, .. }
            | OpKind::NotMatching { left, right, .. } => has_div(left) || has_div(right),
            OpKind::Union(left, right)
            | OpKind::Minus(left, right)
            | OpKind::Intersect(left, right) => has_div(left) || has_div(right),
            OpKind::Let { value, body } => has_div(value) || has_div(body),
            _ => false,
        }
    }

    fn scalar_div(expr: &BoundScalar) -> bool {
        match expr {
            BoundScalar::Binary(BinOp::Div, _, _) => true,
            BoundScalar::Binary(_, left, right) => scalar_div(left) || scalar_div(right),
            BoundScalar::Unary(_, arg) | BoundScalar::The(arg) | BoundScalar::Cast { arg, .. } => {
                scalar_div(arg)
            }
            BoundScalar::If(cond, then_arm, else_arm) => {
                bool_div(cond) || scalar_div(then_arm) || scalar_div(else_arm)
            }
            _ => false,
        }
    }

    fn bool_div(pred: &BoundBool) -> bool {
        match pred {
            BoundBool::Not(inner) => bool_div(inner),
            BoundBool::And(left, right) | BoundBool::Or(left, right) => {
                bool_div(left) || bool_div(right)
            }
            BoundBool::Cmp(left, _, right) => scalar_div(left) || scalar_div(right),
            _ => false,
        }
    }

    fn stable(op: &Op) -> Op {
        let once = rewrite(op).expect("rewrite");
        let twice = rewrite(&once).expect("again");
        assert_eq!(once, twice);
        once
    }

    #[test]
    fn folds_literals_and_does_not_reorder_or_drop_a_fault() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a", "b"]), &[&[0]]);
        let folded = stable(&plan(
            &mut snap,
            rel("R").extend(
                "z",
                ScalarExpr::Binary {
                    op: BinOp::Add,
                    left: Box::new(lit_int(1)),
                    right: Box::new(lit_int(2)),
                },
            ),
        ));
        match &folded.kind {
            OpKind::Extend { items, .. } => {
                assert_eq!(items[0], BoundScalar::Lit(Value::Int(3)));
            }
            other => panic!("extend, got {other:?}"),
        }

        let simplified = stable(&plan(
            &mut snap,
            rel("R").restrict(BoolExpr::Not(Box::new(BoolExpr::Not(Box::new(eq_attr(
                "a", 1,
            )))))),
        ));
        assert!(matches!(
            simplified.kind,
            OpKind::Restrict {
                pred: BoundBool::Cmp(_, CmpOp::Eq, _),
                ..
            }
        ));

        let ordered = stable(&plan(
            &mut snap,
            rel("R").restrict(BoolExpr::And(
                Box::new(BoolExpr::Lit(true)),
                Box::new(BoolExpr::And(
                    Box::new(eq_attr("a", 1)),
                    Box::new(eq_attr("b", 2)),
                )),
            )),
        ));
        match &ordered.kind {
            OpKind::Restrict {
                pred: BoundBool::And(left, right),
                ..
            } => {
                assert!(matches!(
                    left.as_ref(),
                    BoundBool::Cmp(BoundScalar::Attr(attr), _, _) if attr.ordinal == 0
                ));
                assert!(matches!(
                    right.as_ref(),
                    BoundBool::Cmp(BoundScalar::Attr(attr), _, _) if attr.ordinal == 1
                ));
            }
            other => panic!("and, got {other:?}"),
        }

        let kept = stable(&plan(
            &mut snap,
            rel("R").restrict(BoolExpr::Or(
                Box::new(BoolExpr::Cmp(div(1, 0), CmpOp::Eq, lit_int(1))),
                Box::new(BoolExpr::Lit(true)),
            )),
        ));
        assert!(has_div(&kept));
        let dropped = stable(&plan(
            &mut snap,
            rel("R").restrict(BoolExpr::Or(
                Box::new(BoolExpr::Lit(true)),
                Box::new(BoolExpr::Cmp(div(1, 0), CmpOp::Eq, lit_int(1))),
            )),
        ));
        assert!(matches!(dropped.kind, OpKind::Get { .. }));
        assert!(!has_div(&dropped));
    }

    #[test]
    fn restrict_pushes_through_the_listed_operators() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a", "b", "c"]), &[&[0]]);
        base(&mut snap, "Q", ints(&["a", "b", "c"]), &[&[0]]);
        base(&mut snap, "S", ints(&["a", "c", "d"]), &[&[0]]);
        let pushed = stable(&plan(
            &mut snap,
            rel("R").project(["a", "b"]).restrict(eq_attr("a", 1)),
        ));
        match &pushed.kind {
            OpKind::Project { input, keep } => {
                assert_eq!(keep, &[0, 1]);
                assert!(matches!(input.kind, OpKind::Restrict { .. }));
            }
            other => panic!("project, got {other:?}"),
        }
        let extended = stable(&plan(
            &mut snap,
            rel("R").extend("z", lit_int(1)).restrict(eq_attr("a", 1)),
        ));
        assert!(matches!(
            extended.kind,
            OpKind::Extend {
                input: ref child,
                ..
            } if matches!(child.kind, OpKind::Restrict { .. })
        ));
        let stayed = stable(&plan(
            &mut snap,
            rel("R").extend("z", lit_int(1)).restrict(eq_attr("z", 1)),
        ));
        assert!(matches!(stayed.kind, OpKind::Restrict { .. }));

        let unioned = stable(&plan(
            &mut snap,
            rel("R").union(rel("R")).restrict(eq_attr("a", 1)),
        ));
        match &unioned.kind {
            OpKind::Union(left, right) => {
                assert!(matches!(left.kind, OpKind::Restrict { .. }));
                assert!(matches!(right.kind, OpKind::Restrict { .. }));
            }
            other => panic!("union, got {other:?}"),
        }
        let difference = stable(&plan(
            &mut snap,
            rel("R").minus(rel("Q")).restrict(eq_attr("a", 1)),
        ));
        match &difference.kind {
            OpKind::Minus(left, right) => {
                assert!(matches!(left.kind, OpKind::Restrict { .. }));
                assert!(matches!(right.kind, OpKind::Get { .. }));
            }
            other => panic!("minus, got {other:?}"),
        }

        let split = stable(&plan(
            &mut snap,
            rel("R").join(rel("S")).restrict(BoolExpr::And(
                Box::new(eq_attr("b", 1)),
                Box::new(eq_attr("d", 2)),
            )),
        ));
        match &split.kind {
            OpKind::Join { left, right, .. } => {
                assert!(matches!(left.kind, OpKind::Restrict { .. }));
                assert!(matches!(right.kind, OpKind::Restrict { .. }));
            }
            other => panic!("join, got {other:?}"),
        }
    }

    #[test]
    fn dee_dum_and_self_minus_fold_only_when_the_input_cannot_fail() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a", "b"]), &[&[0]]);
        let joined = stable(&plan(&mut snap, rel("R").join(dee())));
        assert!(matches!(joined.kind, OpKind::Get { .. }));
        let emptied = stable(&plan(&mut snap, rel("R").join(dum())));
        assert!(matches!(emptied.kind, OpKind::Literal { rows } if rows.is_empty()));
        let cleared = stable(&plan(&mut snap, rel("R").minus(rel("R"))));
        assert!(matches!(cleared.kind, OpKind::Literal { rows } if rows.is_empty()));
        let restored = stable(&plan(&mut snap, rel("R").union(rel("R").minus(rel("R")))));
        assert!(matches!(restored.kind, OpKind::Get { .. }));

        let failing = rel("R").extend("x", div(1, 0));
        let kept = stable(&plan(&mut snap, failing.clone().join(dum())));
        assert!(matches!(kept.kind, OpKind::Join { .. }));
        assert!(has_div(&kept));
        let minus = stable(&plan(&mut snap, failing.clone().minus(failing)));
        assert!(matches!(minus.kind, OpKind::Minus(_, _)));
        assert!(has_div(&minus));
    }

    #[test]
    fn unused_attributes_drop_unless_the_project_would_change_cardinality() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a", "b"]), &[&[0]]);
        base(&mut snap, "S", ints(&["a", "c"]), &[&[0]]);
        let dropped = stable(&plan(
            &mut snap,
            rel("R").extend("z", lit_int(1)).project(["a"]),
        ));
        assert!(matches!(dropped.kind, OpKind::Project { .. }));
        assert!(!matches!(dropped.kind, OpKind::Extend { .. }));
        assert!(!has_extend(&dropped));

        let kept = stable(&plan(
            &mut snap,
            rel("R").extend("z", div(1, 0)).project(["a"]),
        ));
        assert!(has_extend(&kept));
        assert!(has_div(&kept));

        let pushed = stable(&plan(&mut snap, rel("R").join(rel("S")).project(["a"])));
        assert!(matches!(pushed.kind, OpKind::Join { .. }));
        let stayed = stable(&plan(&mut snap, rel("R").join(rel("S")).project(["b"])));
        assert!(matches!(
            stayed.kind,
            OpKind::Project {
                input: ref child,
                ..
            } if matches!(child.kind, OpKind::Join { .. })
        ));
    }

    fn has_extend(op: &Op) -> bool {
        match &op.kind {
            OpKind::Extend { .. } => true,
            OpKind::Project { input, .. } | OpKind::Restrict { input, .. } => has_extend(input),
            OpKind::Join { left, right, .. } => has_extend(left) || has_extend(right),
            _ => false,
        }
    }

    #[test]
    fn adjacent_renames_merge_and_a_round_trip_disappears() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a", "b"]), &[&[0]]);
        let merged = stable(&plan(&mut snap, rel("R").rename("a", "z").rename("z", "c")));
        match &merged.kind {
            OpKind::Rename { input } => {
                assert!(matches!(input.kind, OpKind::Get { .. }));
                assert_eq!(merged.heading.attrs()[0].name, id("c"));
            }
            other => panic!("rename, got {other:?}"),
        }
        let gone = stable(&plan(&mut snap, rel("R").rename("a", "z").rename("z", "a")));
        assert!(matches!(gone.kind, OpKind::Get { .. }));
        assert_eq!(gone.heading.attrs()[0].name, id("a"));
    }

    #[test]
    fn a_plan_over_the_node_cap_is_rejected() {
        let heading = ints(&["a"]);
        let leaf = Op {
            heading: heading.clone(),
            keys: Some(vec![vec![0]]),
            kind: OpKind::Get { rel: RelId(15) },
        };
        let mut op = leaf.clone();
        for _ in 0..MAX_PLAN_NODES {
            op = Op {
                heading: heading.clone(),
                keys: None,
                kind: OpKind::Union(Box::new(op), Box::new(leaf.clone())),
            };
        }
        let err = rewrite(&op).expect_err("cap");
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::PlanNodes)));
    }
}
