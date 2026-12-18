//! `TUPLE` in relation position, and the join that `UNGROUP` of an image is.
//!
//! The shape is a projection or rename wrapped around `MATCHING` whose right
//! input is the current tuple and whose left input is a stored relation, possibly
//! projected or renamed. Shared names are the `MATCHING` pairs.

use crate::error::{Error, ErrorKind, Result};
use crate::value::Heading;

use super::keys::infer_op;
use super::lower::lower;
use super::{Bound, BoundAgg, BoundBool, BoundCaseArm, BoundKind, BoundScalar, Op, OpKind, RelId};

/// A stored image. `on` pairs a matching-left ordinal with an outer ordinal.
/// `projects` are applied to the matching-left tuple, innermost first.
#[derive(Clone, Debug)]
pub(crate) struct ImagePlan {
    pub(crate) rel: RelId,
    pub(crate) to_stored: Vec<u16>,
    pub(crate) on: Vec<(u16, u16)>,
    pub(crate) projects: Vec<Vec<u16>>,
    pub(crate) inner: Bound,
}

/// Recognize `Project`/`Rename` over `Get` (through `Project`/`Rename`) `MATCHING TUPLE`.
pub(crate) fn image_plan(bound: &Bound) -> Option<ImagePlan> {
    let mut projects = Vec::new();
    let (rel, to_stored, on, inner) = peel(bound, &mut projects)?;
    if to_stored.len() != inner.heading.len() {
        return None;
    }
    for (left, _) in &on {
        if usize::from(*left) >= to_stored.len() {
            return None;
        }
    }
    projects.reverse();
    Some(ImagePlan {
        rel,
        to_stored,
        on,
        projects,
        inner,
    })
}

fn peel(
    bound: &Bound,
    projects: &mut Vec<Vec<u16>>,
) -> Option<(RelId, Vec<u16>, Vec<(u16, u16)>, Bound)> {
    match &bound.kind {
        BoundKind::Project { input, keep } => {
            projects.push(keep.clone());
            peel(input, projects)
        }
        BoundKind::Rename { input } => peel(input, projects),
        BoundKind::Matching { left, right, on } => {
            if !matches!(right.kind, BoundKind::Image) {
                return None;
            }
            let (rel, to_stored) = stored_map(left)?;
            Some((rel, to_stored, on.clone(), (**left).clone()))
        }
        _ => None,
    }
}

fn stored_map(bound: &Bound) -> Option<(RelId, Vec<u16>)> {
    match &bound.kind {
        BoundKind::Get { rel } => {
            let map = (0..bound.heading.len())
                .map(|ord| u16::try_from(ord).ok())
                .collect::<Option<Vec<_>>>()?;
            Some((*rel, map))
        }
        BoundKind::Rename { input } => stored_map(input),
        BoundKind::Project { input, keep } => {
            let (rel, inner) = stored_map(input)?;
            let map = keep
                .iter()
                .map(|ord| inner.get(usize::from(*ord)).copied())
                .collect::<Option<Vec<_>>>()?;
            Some((rel, map))
        }
        _ => None,
    }
}

/// True when a scalar reads a stored relation, a `WITH` value, or `TUPLE`.
pub(crate) fn reads_stored_scalar(expr: &BoundScalar) -> bool {
    match expr {
        BoundScalar::Attr(_) | BoundScalar::Lit(_) | BoundScalar::Param(_) => false,
        BoundScalar::Selector { arg, .. }
        | BoundScalar::The(arg)
        | BoundScalar::Unary(_, arg)
        | BoundScalar::Cast { arg, .. } => reads_stored_scalar(arg),
        BoundScalar::Binary(_, left, right) => {
            reads_stored_scalar(left) || reads_stored_scalar(right)
        }
        BoundScalar::If(cond, then_arm, else_arm) => {
            reads_stored_bool(cond)
                || reads_stored_scalar(then_arm)
                || reads_stored_scalar(else_arm)
        }
        BoundScalar::Construct { fields, .. } => fields.iter().any(reads_stored_scalar),
        BoundScalar::Case { scrutinee, arms } => {
            reads_stored_scalar(scrutinee) || arms.iter().any(arm_stored)
        }
        BoundScalar::Tuple { fields, .. } => fields.iter().any(reads_stored_scalar),
        BoundScalar::Rel(inner) => reads_stored_rel(inner),
    }
}

/// True when a predicate reads a stored relation, a `WITH` value, or `TUPLE`.
pub(crate) fn reads_stored_bool(expr: &BoundBool) -> bool {
    match expr {
        BoundBool::Lit(_) => false,
        BoundBool::Not(inner) => reads_stored_bool(inner),
        BoundBool::And(left, right) | BoundBool::Or(left, right) => {
            reads_stored_bool(left) || reads_stored_bool(right)
        }
        BoundBool::Cmp(left, _, right) | BoundBool::StartsWith(left, right) => {
            reads_stored_scalar(left) || reads_stored_scalar(right)
        }
        BoundBool::RelCmp(left, _, right) => reads_stored_rel(left) || reads_stored_rel(right),
        BoundBool::Exists(inner) => reads_stored_rel(inner),
        BoundBool::Is { scrutinee, .. } => reads_stored_scalar(scrutinee),
        BoundBool::Case { scrutinee, arms } => {
            reads_stored_scalar(scrutinee) || arms.iter().any(arm_stored)
        }
    }
}

pub(crate) fn reads_stored_agg(aggs: &[BoundAgg]) -> bool {
    aggs.iter()
        .any(|agg| agg.arg.as_ref().is_some_and(reads_stored_scalar))
}

fn arm_stored(arm: &BoundCaseArm) -> bool {
    arm.guard
        .as_ref()
        .is_some_and(|guard| reads_stored_bool(guard))
        || match &arm.body {
            super::BoundCaseBody::Scalar(expr) => reads_stored_scalar(expr),
            super::BoundCaseBody::Bool(expr) => reads_stored_bool(expr),
        }
}

fn reads_stored_rel(bound: &Bound) -> bool {
    if image_plan(bound).is_some() {
        return true;
    }
    match &bound.kind {
        BoundKind::Get { .. } | BoundKind::Image | BoundKind::WithRef { .. } => true,
        BoundKind::Dee | BoundKind::Dum => false,
        BoundKind::Literal { rows } => rows.iter().flatten().any(reads_stored_scalar),
        BoundKind::Let { value, body } => reads_stored_rel(value) || reads_stored_rel(body),
        BoundKind::Project { input, .. }
        | BoundKind::Rename { input }
        | BoundKind::Group { input, .. }
        | BoundKind::TClose { input, .. }
        | BoundKind::Wrap { input, .. }
        | BoundKind::Ungroup { input, .. }
        | BoundKind::Unwrap { input, .. } => reads_stored_rel(input),
        BoundKind::Restrict { input, pred } => reads_stored_rel(input) || reads_stored_bool(pred),
        BoundKind::Top {
            input, from, to, ..
        } => reads_stored_rel(input) || reads_stored_scalar(from) || reads_stored_scalar(to),
        BoundKind::Join { left, right, .. }
        | BoundKind::Times { left, right }
        | BoundKind::Union(left, right)
        | BoundKind::Minus(left, right)
        | BoundKind::Intersect(left, right)
        | BoundKind::Matching { left, right, .. }
        | BoundKind::NotMatching { left, right, .. } => {
            reads_stored_rel(left) || reads_stored_rel(right)
        }
        BoundKind::Extend { input, items } => {
            reads_stored_rel(input) || items.iter().any(reads_stored_scalar)
        }
        BoundKind::Summarize { input, aggs, .. } => {
            reads_stored_rel(input) || reads_stored_agg(aggs)
        }
        BoundKind::Insert { .. }
        | BoundKind::Delete { .. }
        | BoundKind::Update { .. }
        | BoundKind::Assign { .. }
        | BoundKind::Writes { .. } => false,
    }
}

/// `UNGROUP` of one extend item that is an image, as a join.
///
/// The extend column is the last attribute. Empty images contribute no tuples,
/// which is what the join already does.
pub(crate) fn ungroup_image(op: &Op) -> Result<Option<Op>> {
    let OpKind::Ungroup { input, attr } = &op.kind else {
        return Ok(None);
    };
    let OpKind::Extend {
        input: outer,
        items,
    } = &input.kind
    else {
        return Ok(None);
    };
    if items.len() != 1 {
        return Ok(None);
    }
    let BoundScalar::Rel(image) = &items[0] else {
        return Ok(None);
    };
    let Ok(extend_at) = u16::try_from(outer.heading.len()) else {
        return Ok(None);
    };
    if *attr != extend_at {
        return Ok(None);
    }
    let Some(plan) = image_plan(image) else {
        return Ok(None);
    };
    let right = lower(&plan.inner)?;
    if right.heading.len() != plan.to_stored.len() {
        return Err(internal("image ungroup"));
    }
    let join_on: Vec<(u16, u16)> = plan
        .on
        .iter()
        .map(|(inner, outer_ord)| (*outer_ord, *inner))
        .collect();
    let sources = image_sources(&plan)?;
    let outer_width = outer.heading.len();
    let mut keep = (0..outer_width)
        .map(|ord| u16::try_from(ord).ok())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| internal("image ungroup"))?;
    for src in sources {
        keep.push(right_output_ord(
            outer_width,
            right.heading.len(),
            &join_on,
            src,
        )?);
    }
    if keep.len() != op.heading.len() {
        return Err(internal("image ungroup"));
    }
    let shared = join_on.len();
    let join_width = outer_width + right.heading.len() - shared;
    let identity = keep.len() == join_width
        && keep
            .iter()
            .enumerate()
            .all(|(index, ord)| *ord == index as u16);
    let join_heading = if identity {
        op.heading.clone()
    } else {
        join_heading(&outer.heading, &right.heading, &join_on)?
    };
    let join = stamp(Op {
        heading: join_heading,
        keys: None,
        kind: OpKind::Join {
            left: outer.clone(),
            right: Box::new(right),
            on: join_on,
        },
    });
    if identity {
        return Ok(Some(Op {
            heading: op.heading.clone(),
            keys: join.keys.clone(),
            kind: join.kind,
        }));
    }
    Ok(Some(stamp(Op {
        heading: op.heading.clone(),
        keys: None,
        kind: OpKind::Project {
            input: Box::new(join),
            keep,
        },
    })))
}

fn image_sources(plan: &ImagePlan) -> Result<Vec<u16>> {
    let mut current = (0..plan.to_stored.len())
        .map(|ord| u16::try_from(ord).ok())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| internal("image ungroup"))?;
    for keep in &plan.projects {
        let mut next = Vec::with_capacity(keep.len());
        for ord in keep {
            let Some(src) = current.get(usize::from(*ord)).copied() else {
                return Err(internal("image ungroup"));
            };
            next.push(src);
        }
        current = next;
    }
    Ok(current)
}

fn right_output_ord(
    outer_width: usize,
    right_width: usize,
    on: &[(u16, u16)],
    right_ord: u16,
) -> Result<u16> {
    if let Some((left, _)) = on.iter().find(|(_, right)| *right == right_ord) {
        return Ok(*left);
    }
    let mut pos = outer_width;
    for ord in 0..right_width {
        let Ok(ord) = u16::try_from(ord) else {
            return Err(internal("image ungroup"));
        };
        if on.iter().any(|(_, right)| *right == ord) {
            continue;
        }
        if ord == right_ord {
            return u16::try_from(pos).map_err(|_| internal("image ungroup"));
        }
        pos += 1;
    }
    Err(internal("image ungroup"))
}

fn join_heading(left: &Heading, right: &Heading, on: &[(u16, u16)]) -> Result<Heading> {
    let shared: std::collections::BTreeSet<u16> = on.iter().map(|(_, ord)| *ord).collect();
    let mut attrs = left
        .attrs()
        .iter()
        .map(|attr| (attr.name.clone(), attr.ty.clone()))
        .collect::<Vec<_>>();
    for attr in right.attrs() {
        if shared.contains(&attr.ordinal) {
            continue;
        }
        attrs.push((attr.name.clone(), attr.ty.clone()));
    }
    Heading::try_new(attrs)
}

fn stamp(mut op: Op) -> Op {
    if !matches!(op.kind, OpKind::Get { .. }) {
        op.keys = infer_op(&op);
    }
    op
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}
