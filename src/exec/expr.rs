//! One-tuple scalar and predicate walk.
//!
//! The oracle evaluates the tree. An unselected `CASE` arm is not entered.
//! `params[0]` is `$1`. `AND` and `OR` skip the right child when the left decides.

use crate::error::Result;
use crate::logical::{BoundAgg, BoundBool, BoundScalar, TypeEnv};
use crate::value::{Heading, Tuple, TypeRef, Value};

use super::interpret::{eval_aggregate, eval_bool_at, eval_scalar_at, eval_scalar_row};

/// Predicate on the current tuple.
pub(crate) fn eval_bool(
    types: &mut TypeEnv,
    params: &[Value],
    heading: &Heading,
    tuple: &Tuple,
    pred: &BoundBool,
) -> Result<bool> {
    eval_bool_at(types, params, heading, tuple, pred)
}

/// Scalar with no current tuple: a literal field, a parameter, or an index bound.
pub(crate) fn eval_scalar(
    types: &mut TypeEnv,
    params: &[Value],
    expr: &BoundScalar,
) -> Result<Value> {
    eval_scalar_at(types, params, expr)
}

/// Scalar against the current tuple. Extend items do not see their siblings.
pub(crate) fn eval_extend_item(
    types: &mut TypeEnv,
    params: &[Value],
    heading: &Heading,
    tuple: &Tuple,
    expr: &BoundScalar,
) -> Result<Value> {
    eval_scalar_row(types, params, heading, tuple, expr)
}

/// Aggregate over the tuples of one group. `members` is empty only for a grand aggregate.
pub(crate) fn eval_group_aggregate(
    types: &mut TypeEnv,
    params: &[Value],
    heading: &Heading,
    agg: &BoundAgg,
    ty: &TypeRef,
    members: &[Tuple],
) -> Result<Value> {
    eval_aggregate(types, params, heading, agg, ty, members)
}
