//! Bound-algebra oracle.
//!
//! [`interpret`] binds a [`RelExpr`] and evaluates the [`Bound`] tree. One path
//! serves the tests. [`interpret_writes`] lowers sugar writes and runs every arm
//! against the pre-statement snapshot. A `CASE` that matches no arm returns
//! [`ErrorKind::Internal`]. Bind rejects a case that is not exhaustive, so that
//! path is only a safety net.
//!
//! [`RelExpr`]: crate::ast::RelExpr
//! [`Bound`]: crate::logical::Bound
//! [`ErrorKind::Internal`]: crate::error::ErrorKind::Internal
//!
//! The executor evaluates scalars through [`eval_bool_at`], [`eval_scalar_at`],
//! and [`eval_scalar_row`]. Aggregates go through [`eval_aggregate`].
//! Relation-level arms stay test-only until a later pass calls them.
#![cfg_attr(not(test), allow(dead_code))]

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::ast::{AggFunc, BinOp, BoolExpr, CmpOp, RelCmpOp, RelExpr, TypeDef, UnaryOp, Write};
use crate::error::{ConstraintKind, Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_TUPLE_BYTES, MAX_VALUE_NESTING};
use crate::logical::{
    AttrRef, Bound, BoundAgg, BoundBool, BoundCaseArm, BoundCaseBody, BoundKind, BoundPattern,
    BoundScalar, CatalogSnapshot, Op, OpKind, RelId, RelKind, StoredRel, TypeEnv, bind_constraint,
    bind_query, bind_writes, lower,
};
use crate::value::{Heading, Ident, RelationValue, Tuple, TypeRef, Value};

const MAX_EVAL_DEPTH: u32 = 256;

/// Relations, parameters, and scalar types the oracle can see.
///
/// Built-in `Option` is installed at type id 10. Instantiations such as `Option<Int>`
/// allocate from 100 upward and stay for the life of this map.
#[derive(Debug)]
pub struct Env {
    rels: HashMap<Ident, RelationValue>,
    types: TypeEnv,
    params: Vec<Value>,
}

#[derive(Clone)]
struct Typed {
    value: Value,
    ty: TypeRef,
}

struct Row<'a> {
    heading: Option<&'a Heading>,
    tuple: Option<&'a Tuple>,
    binders: &'a [Typed],
}

impl Row<'static> {
    fn closed() -> Self {
        Self {
            heading: None,
            tuple: None,
            binders: &[],
        }
    }
}

/// What an image probe returns. `Exists` stops at the first tuple.
pub(crate) enum Hosted {
    Rows(RelationValue),
    Exists(bool),
}

/// Stored relations and image probes for one tuple. The executor implements this.
pub(crate) trait RelHost {
    fn image(
        &mut self,
        bound: &Bound,
        heading: &Heading,
        tuple: &Tuple,
        exists_only: bool,
    ) -> Result<Option<Hosted>>;
    fn relation(&mut self, id: RelId, heading: &Heading) -> Result<RelationValue>;
    fn with_rel(&mut self, slot: u16) -> Result<Option<RelationValue>>;
    fn with_stack(&mut self) -> Vec<RelationValue>;
}

struct Eval<'a> {
    env: &'a mut Env,
    rels: &'a HashMap<RelId, RelationValue>,
    withs: Vec<RelationValue>,
    /// Tuple in scope for `TUPLE` while a nested relation is evaluated.
    image: Option<(Heading, Tuple)>,
    host: Option<&'a mut dyn RelHost>,
}

impl Env {
    /// An empty database with built-in `Option<T>`.
    pub fn new() -> Self {
        Self {
            rels: HashMap::new(),
            types: TypeEnv::new(),
            params: Vec::new(),
        }
    }

    /// `$1` is `params[0]`.
    pub fn set_params(&mut self, params: Vec<Value>) {
        self.params = params;
    }

    /// Insert a base relation. The name must be new. Sum types in the heading are interned.
    pub fn insert_rel(&mut self, name: &str, relation: RelationValue) -> Result<()> {
        let name = Ident::new(name)?;
        if self.rels.contains_key(&name) {
            return Err(type_err(format!("duplicate relation `{name}`")));
        }
        self.types.intern_heading(relation.heading())?;
        self.rels.insert(name, relation);
        Ok(())
    }

    /// Register a possrep or a sum. A generic template cannot carry a constraint.
    pub fn define(&mut self, def: &TypeDef) -> Result<()> {
        self.types.define(def)
    }

    /// An empty relation map with a catalog-loaded type environment.
    pub(crate) fn with_types(types: TypeEnv) -> Self {
        Self {
            rels: HashMap::new(),
            types,
            params: Vec::new(),
        }
    }
}

/// Evaluate `expr`. Instantiations created while binding stay in `env`.
pub fn interpret(env: &mut Env, expr: &RelExpr) -> Result<RelationValue> {
    let (rels, by_id) = catalog(env)?;
    let params = param_types(env)?;
    let mut snap = CatalogSnapshot {
        rels,
        types: env.types.clone(),
        params,
        operators: std::collections::BTreeMap::new(),
    };
    let bound = bind_query(&mut snap, expr);
    env.types = snap.types;
    let bound = bound?;
    let mut ev = Eval {
        env,
        rels: &by_id,
        withs: Vec::new(),
        image: None,
        host: None,
    };
    ev.eval_bound(&bound, 0)
}

/// Run one write statement. Every arm reads the relations as they were before
/// the statement, and a failure installs nothing. One target returns that
/// relation. Several targets return `TABLE_DUM`.
pub fn interpret_writes(env: &mut Env, writes: &[Write]) -> Result<RelationValue> {
    let (rels, by_id) = catalog(env)?;
    let params = param_types(env)?;
    let mut snap = CatalogSnapshot {
        rels,
        types: env.types.clone(),
        params,
        operators: std::collections::BTreeMap::new(),
    };
    let bound = bind_writes(&mut snap, writes);
    env.types = snap.types;
    let bound = bound?;
    let op = lower(&bound)?;
    let mut names = HashMap::new();
    for (name, stored) in &snap.rels {
        names.insert(stored.id, name.clone());
    }
    let staged = {
        let mut ev = Eval {
            env,
            rels: &by_id,
            withs: Vec::new(),
            image: None,
            host: None,
        };
        ev.stage_statement(&op)?
    };
    let result = match staged.as_slice() {
        [(_, relation)] => relation.clone(),
        _ => RelationValue::try_new(Heading::empty(), [])?,
    };
    for (id, relation) in staged {
        let name = names
            .get(&id)
            .cloned()
            .ok_or_else(|| internal("relation"))?;
        env.rels.insert(name, relation);
    }
    Ok(result)
}

/// Evaluate an already bound plan. The rewriter compares this with the original tree.
pub fn interpret_op(env: &mut Env, op: &Op) -> Result<RelationValue> {
    let (_rels, by_id) = catalog(env)?;
    let mut ev = Eval {
        env,
        rels: &by_id,
        withs: Vec::new(),
        image: None,
        host: None,
    };
    ev.eval_op(op, 0)
}

/// Evaluate `pred` against one tuple. An unselected `CASE` arm is not evaluated.
/// `params[0]` is `$1`. Relation comparisons read this empty oracle catalog and
/// are not the executor's subquery path.
pub(crate) fn eval_bool_at(
    types: &mut TypeEnv,
    params: &[Value],
    heading: &Heading,
    tuple: &Tuple,
    pred: &BoundBool,
) -> Result<bool> {
    with_types(types, params, |ev| {
        let row = Row {
            heading: Some(heading),
            tuple: Some(tuple),
            binders: &[],
        };
        ev.eval_bool(&row, pred, 0)
    })
}

/// Evaluate `expr` with no current tuple. Literals, parameters, and constructors use this.
pub(crate) fn eval_scalar_at(
    types: &mut TypeEnv,
    params: &[Value],
    expr: &BoundScalar,
) -> Result<Value> {
    with_types(types, params, |ev| {
        let row = Row::closed();
        Ok(ev.eval_scalar(&row, expr, 0)?.value)
    })
}

/// Evaluate `expr` against one tuple. Extend items and aggregate arguments use this.
pub(crate) fn eval_scalar_row(
    types: &mut TypeEnv,
    params: &[Value],
    heading: &Heading,
    tuple: &Tuple,
    expr: &BoundScalar,
) -> Result<Value> {
    with_types(types, params, |ev| {
        let row = Row {
            heading: Some(heading),
            tuple: Some(tuple),
            binders: &[],
        };
        Ok(ev.eval_scalar(&row, expr, 0)?.value)
    })
}

/// One aggregate over `members`. An empty slice is the grand-aggregate rule.
pub(crate) fn eval_aggregate(
    types: &mut TypeEnv,
    params: &[Value],
    heading: &Heading,
    agg: &BoundAgg,
    ty: &TypeRef,
    members: &[Tuple],
) -> Result<Value> {
    with_types(types, params, |ev| {
        ev.aggregate(heading, agg, ty, members, 0)
    })
}

fn with_types<T>(
    types: &mut TypeEnv,
    params: &[Value],
    body: impl FnOnce(&mut Eval<'_>) -> Result<T>,
) -> Result<T> {
    let mut env = Env {
        rels: HashMap::new(),
        types: TypeEnv::new(),
        params: params.to_vec(),
    };
    std::mem::swap(&mut env.types, types);
    let rels = HashMap::new();
    let outcome = {
        let mut ev = Eval {
            env: &mut env,
            rels: &rels,
            withs: Vec::new(),
            image: None,
            host: None,
        };
        body(&mut ev)
    };
    std::mem::swap(&mut env.types, types);
    outcome
}

fn hosted<T>(
    types: &mut TypeEnv,
    params: &[Value],
    withs: Vec<RelationValue>,
    host: &mut dyn RelHost,
    body: impl FnOnce(&mut Eval<'_>) -> Result<T>,
) -> Result<T> {
    let mut env = Env {
        rels: HashMap::new(),
        types: TypeEnv::new(),
        params: params.to_vec(),
    };
    std::mem::swap(&mut env.types, types);
    let rels = HashMap::new();
    let outcome = {
        let mut ev = Eval {
            env: &mut env,
            rels: &rels,
            withs,
            image: None,
            host: Some(host),
        };
        body(&mut ev)
    };
    std::mem::swap(&mut env.types, types);
    outcome
}

/// Evaluate `pred` against one tuple, loading relations and images through `host`.
pub(crate) fn eval_bool_hosted(
    types: &mut TypeEnv,
    params: &[Value],
    heading: &Heading,
    tuple: &Tuple,
    pred: &BoundBool,
    host: &mut dyn RelHost,
) -> Result<bool> {
    let withs = host.with_stack();
    hosted(types, params, withs, host, |ev| {
        let row = Row {
            heading: Some(heading),
            tuple: Some(tuple),
            binders: &[],
        };
        ev.eval_bool(&row, pred, 0)
    })
}

/// Evaluate `expr` against one tuple, loading relations and images through `host`.
pub(crate) fn eval_scalar_hosted(
    types: &mut TypeEnv,
    params: &[Value],
    heading: &Heading,
    tuple: &Tuple,
    expr: &BoundScalar,
    host: &mut dyn RelHost,
) -> Result<Value> {
    let withs = host.with_stack();
    hosted(types, params, withs, host, |ev| {
        let row = Row {
            heading: Some(heading),
            tuple: Some(tuple),
            binders: &[],
        };
        Ok(ev.eval_scalar(&row, expr, 0)?.value)
    })
}

/// One aggregate over `members`. Image arguments see each member through `host`.
pub(crate) fn eval_aggregate_hosted(
    types: &mut TypeEnv,
    params: &[Value],
    heading: &Heading,
    agg: &BoundAgg,
    ty: &TypeRef,
    members: &[Tuple],
    host: &mut dyn RelHost,
) -> Result<Value> {
    let withs = host.with_stack();
    hosted(types, params, withs, host, |ev| {
        ev.aggregate(heading, agg, ty, members, 0)
    })
}

fn catalog(env: &Env) -> Result<(BTreeMap<Ident, StoredRel>, HashMap<RelId, RelationValue>)> {
    let mut names: Vec<&Ident> = env.rels.keys().collect();
    names.sort();
    let mut rels = BTreeMap::new();
    let mut by_id = HashMap::new();
    for (index, name) in names.into_iter().enumerate() {
        let relation = env
            .rels
            .get(name)
            .cloned()
            .ok_or_else(|| internal("relation"))?;
        let offset = u32::try_from(index).map_err(|_| internal("rel id"))?;
        let id = RelId(
            15u32
                .checked_add(offset)
                .ok_or_else(|| internal("rel id"))?,
        );
        rels.insert(
            name.clone(),
            StoredRel {
                id,
                heading: relation.heading().clone(),
                kind: RelKind::Base,
                view: None,
                keys: Vec::new(),
            },
        );
        by_id.insert(id, relation);
    }
    Ok((rels, by_id))
}

/// A database constraint has no current tuple. `rels` holds each base relation the predicate reads.
pub(crate) fn eval_closed_bool(
    types: &TypeEnv,
    rels: &HashMap<RelId, RelationValue>,
    pred: &BoundBool,
) -> Result<bool> {
    let mut env = Env {
        rels: HashMap::new(),
        types: types.clone(),
        params: Vec::new(),
    };
    let mut eval = Eval {
        env: &mut env,
        rels,
        withs: Vec::new(),
        image: None,
        host: None,
    };
    eval.eval_bool(&Row::closed(), pred, 0)
}

fn param_types(env: &Env) -> Result<Vec<TypeRef>> {
    let mut types = Vec::with_capacity(env.params.len());
    for value in &env.params {
        types.push(type_of_value(env, value)?);
    }
    Ok(types)
}

impl Eval<'_> {
    fn ask_rows(
        &mut self,
        heading: &Heading,
        tuple: &Tuple,
        bound: &Bound,
    ) -> Result<Option<RelationValue>> {
        let Some(host) = self.host.as_mut() else {
            return Ok(None);
        };
        match host.image(bound, heading, tuple, false)? {
            Some(Hosted::Rows(relation)) => Ok(Some(relation)),
            Some(Hosted::Exists(_)) => Err(internal("image")),
            None => Ok(None),
        }
    }

    fn ask_exists(&mut self, row: &Row<'_>, bound: &Bound) -> Result<Option<bool>> {
        let (Some(heading), Some(tuple)) = (row.heading, row.tuple) else {
            return Ok(None);
        };
        let Some(host) = self.host.as_mut() else {
            return Ok(None);
        };
        match host.image(bound, heading, tuple, true)? {
            Some(Hosted::Exists(hit)) => Ok(Some(hit)),
            Some(Hosted::Rows(relation)) => Ok(Some(!relation.is_empty())),
            None => Ok(None),
        }
    }

    fn eval_bound(&mut self, bound: &Bound, depth: u32) -> Result<RelationValue> {
        let depth = deepen(depth)?;
        if self.host.is_some()
            && let Some((heading, tuple)) = self.image.clone()
            && let Some(rel) = self.ask_rows(&heading, &tuple, bound)?
        {
            return Ok(rel);
        }
        let heading = &bound.heading;
        match &bound.kind {
            BoundKind::Get { rel } => {
                let id = *rel;
                if self.host.is_some() {
                    let stored = heading.clone();
                    if let Some(host) = self.host.as_mut() {
                        return host.relation(id, &stored);
                    }
                }
                self.rels
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| internal("relation"))
            }
            BoundKind::Literal { rows } => self.eval_literal(heading, rows, depth),
            BoundKind::Dee => {
                RelationValue::try_new(Heading::empty(), [Tuple::new(Vec::<Value>::new())])
            }
            BoundKind::Dum => RelationValue::try_new(Heading::empty(), []),
            BoundKind::Image => {
                let Some((_, tuple)) = &self.image else {
                    return Err(type_err("TUPLE needs a current tuple"));
                };
                if tuple.len() != heading.len() {
                    return Err(internal("image tuple"));
                }
                RelationValue::try_new(heading.clone(), [tuple.clone()])
            }
            BoundKind::Let { value, body } => {
                let value = self.eval_bound(value, depth)?;
                self.withs.push(value);
                let result = self.eval_bound(body, depth);
                self.withs.pop();
                result
            }
            BoundKind::WithRef { slot } => {
                let slot = *slot;
                if let Some(value) = self.withs.get(usize::from(slot)).cloned() {
                    return Ok(value);
                }
                if let Some(host) = self.host.as_mut()
                    && let Some(value) = host.with_rel(slot)?
                {
                    return Ok(value);
                }
                Err(internal("with"))
            }
            BoundKind::Project { input, keep } => {
                let relation = self.eval_bound(input, depth)?;
                let mut rows = Vec::new();
                for tuple in relation.iter() {
                    rows.push(Tuple::new(taken(tuple, keep)?));
                }
                RelationValue::try_new(heading.clone(), rows)
            }
            BoundKind::Restrict { input, pred } => {
                let relation = self.eval_bound(input, depth)?;
                let mut rows = Vec::new();
                for tuple in relation.iter() {
                    let saved = self.image.clone();
                    self.image = Some((relation.heading().clone(), tuple.clone()));
                    let row = Row {
                        heading: Some(relation.heading()),
                        tuple: Some(tuple),
                        binders: &[],
                    };
                    let keep = self.eval_bool(&row, pred, depth);
                    self.image = saved;
                    if keep? {
                        rows.push(tuple.clone());
                    }
                }
                RelationValue::try_new(heading.clone(), rows)
            }
            BoundKind::Rename { input } => {
                let relation = self.eval_bound(input, depth)?;
                RelationValue::try_new(heading.clone(), relation.iter().cloned())
            }
            BoundKind::Join { left, right, on } => {
                let left = self.eval_bound(left, depth)?;
                let right = self.eval_bound(right, depth)?;
                self.eval_join(&left, &right, on, heading)
            }
            BoundKind::Times { left, right } => {
                let left = self.eval_bound(left, depth)?;
                let right = self.eval_bound(right, depth)?;
                let mut rows = Vec::new();
                for left_tuple in left.iter() {
                    for right_tuple in right.iter() {
                        let mut values = left_tuple.values().to_vec();
                        values.extend(right_tuple.values().iter().cloned());
                        rows.push(Tuple::new(values));
                    }
                }
                RelationValue::try_new(heading.clone(), rows)
            }
            BoundKind::Union(left, right) => self.eval_set(left, right, SetOp::Union, depth),
            BoundKind::Minus(left, right) => self.eval_set(left, right, SetOp::Minus, depth),
            BoundKind::Intersect(left, right) => {
                self.eval_set(left, right, SetOp::Intersect, depth)
            }
            BoundKind::Matching { left, right, on } => {
                self.eval_semi(left, right, on, false, depth)
            }
            BoundKind::NotMatching { left, right, on } => {
                self.eval_semi(left, right, on, true, depth)
            }
            BoundKind::Extend { input, items } => self.eval_extend(input, items, heading, depth),
            BoundKind::Summarize { input, group, aggs } => {
                self.eval_summarize(input, group, aggs, heading, depth)
            }
            BoundKind::Group { input, cols } => self.eval_group(input, cols, heading, depth),
            BoundKind::TClose { input, from, to } => {
                self.eval_tclose(input, *from, *to, heading, depth)
            }
            BoundKind::Top { .. } => self.eval_top(bound, depth),
            BoundKind::Ungroup { input, attr } => self.eval_ungroup(input, *attr, heading, depth),
            BoundKind::Wrap { input, cols } => self.eval_wrap(input, cols, heading, depth),
            BoundKind::Unwrap { input, attr } => self.eval_unwrap(input, *attr, heading, depth),
            BoundKind::Insert { .. }
            | BoundKind::Delete { .. }
            | BoundKind::Update { .. }
            | BoundKind::Assign { .. }
            | BoundKind::Writes { .. } => Err(unsupported("write")),
        }
    }

    fn eval_tclose(
        &mut self,
        input: &Bound,
        from: u16,
        to: u16,
        heading: &Heading,
        depth: u32,
    ) -> Result<RelationValue> {
        let relation = self.eval_bound(input, depth)?;
        let from_i = usize::from(from);
        let to_i = usize::from(to);
        let mut adj: HashMap<Value, Vec<Value>> = HashMap::new();
        let mut seen: HashSet<(Value, Value)> = HashSet::new();
        let mut rows = Vec::new();
        let mut delta = Vec::new();
        for tuple in relation.iter() {
            let start = tuple
                .values()
                .get(from_i)
                .ok_or_else(|| internal("ordinal"))?
                .clone();
            let end = tuple
                .values()
                .get(to_i)
                .ok_or_else(|| internal("ordinal"))?
                .clone();
            adj.entry(start.clone()).or_default().push(end.clone());
            if seen.insert((start.clone(), end.clone())) {
                rows.push(tuple.clone());
                delta.push((start, end));
            }
        }
        let template = rows.first().map(|tuple| tuple.values().to_vec());
        while !delta.is_empty() {
            let mut next = Vec::new();
            for (start, mid) in delta {
                let Some(ends) = adj.get(&mid).cloned() else {
                    continue;
                };
                for end in ends {
                    if !seen.insert((start.clone(), end.clone())) {
                        continue;
                    }
                    let template = template.as_ref().ok_or_else(|| internal("tuple"))?;
                    let mut values = template.clone();
                    values[from_i] = start.clone();
                    values[to_i] = end.clone();
                    rows.push(Tuple::new(values));
                    next.push((start.clone(), end));
                }
            }
            delta = next;
        }
        RelationValue::try_new(heading.clone(), rows)
    }

    fn eval_literal(
        &mut self,
        heading: &Heading,
        rows: &[Vec<BoundScalar>],
        depth: u32,
    ) -> Result<RelationValue> {
        let row = Row::closed();
        let mut tuples = Vec::with_capacity(rows.len());
        for line in rows {
            let mut values = Vec::with_capacity(line.len());
            for scalar in line {
                values.push(self.eval_scalar(&row, scalar, depth)?.value);
            }
            tuples.push(Tuple::new(values));
        }
        RelationValue::try_new(heading.clone(), tuples)
    }

    fn eval_join(
        &mut self,
        left: &RelationValue,
        right: &RelationValue,
        on: &[(u16, u16)],
        heading: &Heading,
    ) -> Result<RelationValue> {
        let shared_right: BTreeSet<u16> = on.iter().map(|(_, ord)| *ord).collect();
        let mut rows = Vec::new();
        for left_tuple in left.iter() {
            for right_tuple in right.iter() {
                if !pairs_agree(
                    self.env,
                    left.heading(),
                    left_tuple,
                    right.heading(),
                    right_tuple,
                    on,
                )? {
                    continue;
                }
                let mut values = left_tuple.values().to_vec();
                for (index, value) in right_tuple.values().iter().enumerate() {
                    let ord = u16::try_from(index).map_err(|_| internal("ordinal"))?;
                    if !shared_right.contains(&ord) {
                        values.push(value.clone());
                    }
                }
                rows.push(Tuple::new(values));
            }
        }
        RelationValue::try_new(heading.clone(), rows)
    }

    fn eval_set(
        &mut self,
        left: &Bound,
        right: &Bound,
        op: SetOp,
        depth: u32,
    ) -> Result<RelationValue> {
        let left = self.eval_bound(left, depth)?;
        let right = self.eval_bound(right, depth)?;
        if left.heading() != right.heading() {
            return Err(type_err("set operands have different headings"));
        }
        let right_rows: BTreeSet<Tuple> = right
            .iter()
            .map(|tuple| align_tuple(right.heading(), tuple, left.heading()))
            .collect::<Result<_>>()?;
        let mut out: Vec<Tuple> = left
            .iter()
            .filter(|tuple| match op {
                SetOp::Union => true,
                SetOp::Minus => !right_rows.contains(*tuple),
                SetOp::Intersect => right_rows.contains(*tuple),
            })
            .cloned()
            .collect();
        if matches!(op, SetOp::Union) {
            out.extend(right_rows);
        }
        RelationValue::try_new(left.heading().clone(), out)
    }

    fn eval_semi(
        &mut self,
        left: &Bound,
        right: &Bound,
        on: &[(u16, u16)],
        anti: bool,
        depth: u32,
    ) -> Result<RelationValue> {
        let left = self.eval_bound(left, depth)?;
        let right = self.eval_bound(right, depth)?;
        let mut rows = Vec::new();
        for tuple in left.iter() {
            let mut matched = false;
            for other in right.iter() {
                if pairs_agree(self.env, left.heading(), tuple, right.heading(), other, on)? {
                    matched = true;
                    break;
                }
            }
            if matched != anti {
                rows.push(tuple.clone());
            }
        }
        RelationValue::try_new(left.heading().clone(), rows)
    }

    fn eval_extend(
        &mut self,
        input: &Bound,
        items: &[BoundScalar],
        heading: &Heading,
        depth: u32,
    ) -> Result<RelationValue> {
        let relation = self.eval_bound(input, depth)?;
        if relation.is_empty() {
            return RelationValue::try_new(heading.clone(), []);
        }
        let mut rows = Vec::new();
        for tuple in relation.iter() {
            let row = Row {
                heading: Some(relation.heading()),
                tuple: Some(tuple),
                binders: &[],
            };
            let mut values = tuple.values().to_vec();
            for item in items {
                values.push(self.eval_scalar(&row, item, depth)?.value);
            }
            rows.push(Tuple::new(values));
        }
        RelationValue::try_new(heading.clone(), rows)
    }

    fn eval_summarize(
        &mut self,
        input: &Bound,
        group: &[u16],
        aggs: &[BoundAgg],
        heading: &Heading,
        depth: u32,
    ) -> Result<RelationValue> {
        let relation = self.eval_bound(input, depth)?;
        if group.is_empty() {
            let members: Vec<Tuple> = relation.iter().cloned().collect();
            let row =
                self.summarize_one(relation.heading(), group, aggs, heading, &members, depth)?;
            return RelationValue::try_new(heading.clone(), [row]);
        }
        if relation.is_empty() {
            return RelationValue::try_new(heading.clone(), []);
        }
        let mut rows = Vec::new();
        for (_, members) in bucket(&relation, group)? {
            rows.push(self.summarize_one(
                relation.heading(),
                group,
                aggs,
                heading,
                &members,
                depth,
            )?);
        }
        RelationValue::try_new(heading.clone(), rows)
    }

    fn summarize_one(
        &mut self,
        input: &Heading,
        group: &[u16],
        aggs: &[BoundAgg],
        heading: &Heading,
        members: &[Tuple],
        depth: u32,
    ) -> Result<Tuple> {
        let mut values = match members.first() {
            Some(first) => taken(first, group)?,
            None => Vec::new(),
        };
        for (index, agg) in aggs.iter().enumerate() {
            let ty = heading
                .attrs()
                .get(group.len() + index)
                .ok_or_else(|| internal("aggregate"))?
                .ty
                .clone();
            values.push(self.aggregate(input, agg, &ty, members, depth)?);
        }
        Ok(Tuple::new(values))
    }

    fn aggregate(
        &mut self,
        heading: &Heading,
        agg: &BoundAgg,
        ty: &TypeRef,
        members: &[Tuple],
        depth: u32,
    ) -> Result<Value> {
        if agg.func == AggFunc::Count {
            let count = i64::try_from(members.len()).map_err(|_| arith("COUNT overflow"))?;
            return Ok(Value::Int(count));
        }
        if members.is_empty() {
            return Err(empty_aggregate(agg.func));
        }
        let Some(expr) = &agg.arg else {
            return Err(internal("aggregate argument"));
        };
        match agg.func {
            AggFunc::Count => Err(internal("aggregate argument")),
            AggFunc::Sum => self.fold_sum(heading, expr, ty, members, depth),
            AggFunc::Min => self.fold_extreme(heading, expr, ty, members, depth, true),
            AggFunc::Max => self.fold_extreme(heading, expr, ty, members, depth, false),
            AggFunc::And => self.fold_bool(heading, expr, members, depth, true),
            AggFunc::Or => self.fold_bool(heading, expr, members, depth, false),
        }
    }

    fn fold_sum(
        &mut self,
        heading: &Heading,
        expr: &BoundScalar,
        ty: &TypeRef,
        members: &[Tuple],
        depth: u32,
    ) -> Result<Value> {
        let Some((first, rest)) = members.split_first() else {
            return Err(internal("empty aggregate"));
        };
        let mut acc = self.eval_member(heading, expr, ty, first, depth)?;
        for tuple in rest {
            let next = self.eval_member(heading, expr, ty, tuple, depth)?;
            acc = eval_binary(
                BinOp::Add,
                Typed {
                    value: acc,
                    ty: ty.clone(),
                },
                Typed {
                    value: next,
                    ty: ty.clone(),
                },
            )?
            .value;
        }
        Ok(acc)
    }

    fn fold_extreme(
        &mut self,
        heading: &Heading,
        expr: &BoundScalar,
        ty: &TypeRef,
        members: &[Tuple],
        depth: u32,
        want_min: bool,
    ) -> Result<Value> {
        let Some((first, rest)) = members.split_first() else {
            return Err(internal("empty aggregate"));
        };
        let mut best = self.eval_member(heading, expr, ty, first, depth)?;
        for tuple in rest {
            let next = self.eval_member(heading, expr, ty, tuple, depth)?;
            let order = cmp_value(self.env, ty, &best, ty, &next)?;
            let replace = if want_min {
                order == Ordering::Greater
            } else {
                order == Ordering::Less
            };
            if replace {
                best = next;
            }
        }
        Ok(best)
    }

    fn fold_bool(
        &mut self,
        heading: &Heading,
        expr: &BoundScalar,
        members: &[Tuple],
        depth: u32,
        conjunction: bool,
    ) -> Result<Value> {
        let mut acc = conjunction;
        for tuple in members {
            let next = self.eval_member(heading, expr, &builtin("Bool"), tuple, depth)?;
            let Value::Bool(bit) = next else {
                return Err(internal("boolean aggregate"));
            };
            acc = if conjunction { acc && bit } else { acc || bit };
        }
        Ok(Value::Bool(acc))
    }

    fn eval_member(
        &mut self,
        heading: &Heading,
        expr: &BoundScalar,
        ty: &TypeRef,
        tuple: &Tuple,
        depth: u32,
    ) -> Result<Value> {
        let row = Row {
            heading: Some(heading),
            tuple: Some(tuple),
            binders: &[],
        };
        let typed = self.eval_scalar(&row, expr, depth)?;
        if typed.ty != *ty {
            return Err(internal("scalar type changed"));
        }
        Ok(typed.value)
    }

    fn eval_group(
        &mut self,
        input: &Bound,
        cols: &[u16],
        heading: &Heading,
        depth: u32,
    ) -> Result<RelationValue> {
        let relation = self.eval_bound(input, depth)?;
        let keep = keep_ords(relation.heading(), cols);
        let nested = heading_ords(relation.heading(), cols)?;
        if relation.is_empty() {
            if !keep.is_empty() {
                return RelationValue::try_new(heading.clone(), []);
            }
            let value = Value::Relation(RelationValue::try_new(nested, [])?);
            check_nesting(&value)?;
            return RelationValue::try_new(heading.clone(), [Tuple::new(vec![value])]);
        }
        let mut rows = Vec::new();
        for (key, members) in bucket(&relation, &keep)? {
            let mut nested_rows = Vec::with_capacity(members.len());
            for tuple in &members {
                nested_rows.push(Tuple::new(taken(tuple, cols)?));
            }
            let value = Value::Relation(RelationValue::try_new(nested.clone(), nested_rows)?);
            check_nesting(&value)?;
            let mut values = key.values().to_vec();
            values.push(value);
            rows.push(Tuple::new(values));
        }
        RelationValue::try_new(heading.clone(), rows)
    }

    fn eval_wrap(
        &mut self,
        input: &Bound,
        cols: &[u16],
        heading: &Heading,
        depth: u32,
    ) -> Result<RelationValue> {
        let relation = self.eval_bound(input, depth)?;
        let keep = keep_ords(relation.heading(), cols);
        let mut rows = Vec::new();
        for tuple in relation.iter() {
            let mut values = taken(tuple, &keep)?;
            let wrapped = Value::Tuple(Tuple::new(taken(tuple, cols)?));
            check_nesting(&wrapped)?;
            values.push(wrapped);
            rows.push(Tuple::new(values));
        }
        RelationValue::try_new(heading.clone(), rows)
    }

    fn eval_ungroup(
        &mut self,
        input: &Bound,
        attr: u16,
        heading: &Heading,
        depth: u32,
    ) -> Result<RelationValue> {
        let relation = self.eval_bound(input, depth)?;
        let (name, nested) = nested_type(relation.heading(), attr, true)?;
        let pos = usize::from(attr);
        let mut rows = Vec::new();
        for tuple in relation.iter() {
            let Some(value) = tuple.values().get(pos) else {
                return Err(internal("tuple shorter than its heading"));
            };
            let Value::Relation(inner) = value else {
                return Err(type_err(format!("`{name}` is not a relation value")));
            };
            if inner.heading() != &nested {
                return Err(type_err(format!(
                    "`{name}` relation heading does not match its type"
                )));
            }
            for nested_tuple in inner.iter() {
                let aligned = align_tuple(inner.heading(), nested_tuple, &nested)?;
                rows.push(splice(tuple, pos, &aligned)?);
            }
        }
        RelationValue::try_new(heading.clone(), rows)
    }

    fn eval_unwrap(
        &mut self,
        input: &Bound,
        attr: u16,
        heading: &Heading,
        depth: u32,
    ) -> Result<RelationValue> {
        let relation = self.eval_bound(input, depth)?;
        let (name, nested) = nested_type(relation.heading(), attr, false)?;
        let pos = usize::from(attr);
        let mut rows = Vec::new();
        for tuple in relation.iter() {
            let Some(value) = tuple.values().get(pos) else {
                return Err(internal("tuple shorter than its heading"));
            };
            let Value::Tuple(inner) = value else {
                return Err(type_err(format!("`{name}` is not a tuple value")));
            };
            if inner.len() != nested.len() {
                return Err(type_err(format!(
                    "`{name}` tuple width does not match its type"
                )));
            }
            rows.push(splice(tuple, pos, inner)?);
        }
        RelationValue::try_new(heading.clone(), rows)
    }

    fn eval_scalar(&mut self, row: &Row<'_>, expr: &BoundScalar, depth: u32) -> Result<Typed> {
        let depth = deepen(depth)?;
        match expr {
            BoundScalar::Attr(AttrRef { input, ordinal }) => match *input {
                0 => {
                    let heading = row.heading.ok_or_else(|| internal("row"))?;
                    let tuple = row.tuple.ok_or_else(|| internal("row"))?;
                    Ok(Typed {
                        value: slot_at(tuple, *ordinal)?.clone(),
                        ty: ty_at(heading, *ordinal)?.clone(),
                    })
                }
                1 => row
                    .binders
                    .get(usize::from(*ordinal))
                    .cloned()
                    .ok_or_else(|| internal("binder")),
                _ => Err(internal("attribute input")),
            },
            BoundScalar::Lit(value) => lit_typed(value),
            BoundScalar::Param(index) => {
                let value = self
                    .env
                    .params
                    .get(*index as usize)
                    .cloned()
                    .ok_or_else(|| type_err(format!("parameter ${} is not bound", index + 1)))?;
                let ty = type_of_value(self.env, &value)?;
                Ok(Typed { value, ty })
            }
            BoundScalar::Selector { type_id, arg } => self.eval_selector(row, *type_id, arg, depth),
            BoundScalar::The(arg) => self.eval_the(row, arg, depth),
            BoundScalar::Cast { ty, arg } => {
                let arg = self.eval_scalar(row, arg, depth)?;
                self.eval_cast(arg, ty, depth)
            }
            BoundScalar::Unary(op, arg) => {
                let arg = self.eval_scalar(row, arg, depth)?;
                eval_unary(op, arg)
            }
            BoundScalar::Binary(op, left, right) => {
                let left = self.eval_scalar(row, left, depth)?;
                let right = self.eval_scalar(row, right, depth)?;
                eval_binary(*op, left, right)
            }
            BoundScalar::If(cond, then_, else_) => {
                let branch = if self.eval_bool(row, cond, depth)? {
                    then_
                } else {
                    else_
                };
                self.eval_scalar(row, branch, depth)
            }
            BoundScalar::Construct {
                type_id,
                variant_ord,
                fields,
            } => self.eval_construct(row, *type_id, *variant_ord, fields, depth),
            BoundScalar::Case { scrutinee, arms } => {
                self.eval_case_scalar(row, scrutinee, arms, depth)
            }
            BoundScalar::Tuple { heading, fields } => {
                let mut values = Vec::with_capacity(fields.len());
                for field in fields {
                    values.push(self.eval_scalar(row, field, depth)?.value);
                }
                let value = Value::Tuple(Tuple::new(values));
                check_nesting(&value)?;
                Ok(Typed {
                    value,
                    ty: TypeRef::Tuple(heading.clone()),
                })
            }
            BoundScalar::Rel(inner) => {
                let relation = self.eval_nested(row, inner, depth)?;
                let value = Value::Relation(relation.clone());
                check_nesting(&value)?;
                Ok(Typed {
                    value,
                    ty: TypeRef::Relation(relation.heading().clone()),
                })
            }
        }
    }

    /// Evaluate `bound` under `row`. `TUPLE` inside it sees that row.
    fn eval_nested(&mut self, row: &Row<'_>, bound: &Bound, depth: u32) -> Result<RelationValue> {
        let saved = self.image.clone();
        if let (Some(heading), Some(tuple)) = (row.heading, row.tuple) {
            self.image = Some((heading.clone(), tuple.clone()));
        }
        let result = self.eval_bound(bound, depth);
        self.image = saved;
        result
    }

    fn eval_selector(
        &mut self,
        row: &Row<'_>,
        type_id: u32,
        arg: &BoundScalar,
        depth: u32,
    ) -> Result<Typed> {
        let (name, decl) = self.env.types.possrep_by_id(type_id)?;
        let arg = self.eval_scalar(row, arg, depth)?;
        if arg.ty != decl.rep {
            return Err(type_err(format!(
                "selector `{name}` expects its representation"
            )));
        }
        if let Some(constraint) = decl.constraint.clone() {
            self.run_constraint(&name, &constraint, arg.clone(), depth)?;
        }
        Ok(Typed {
            value: Value::Nominal {
                type_id,
                rep: Box::new(arg.value),
            },
            ty: TypeRef::named(name),
        })
    }

    fn eval_the(&mut self, row: &Row<'_>, arg: &BoundScalar, depth: u32) -> Result<Typed> {
        let arg = self.eval_scalar(row, arg, depth)?;
        let TypeRef::Named { name, args } = &arg.ty else {
            return Err(type_err("THE expects a possrep"));
        };
        if !args.is_empty() {
            return Err(type_err("THE expects a possrep"));
        }
        let decl = self.env.types.possrep(name)?;
        let Value::Nominal { type_id, rep } = arg.value else {
            return Err(type_err("THE expects a possrep value"));
        };
        if type_id != decl.type_id {
            return Err(type_err("possrep value does not match its type"));
        }
        Ok(Typed {
            value: *rep,
            ty: decl.rep,
        })
    }

    fn eval_cast(&mut self, arg: Typed, target: &TypeRef, depth: u32) -> Result<Typed> {
        if &arg.ty == target {
            return Ok(Typed {
                value: arg.value,
                ty: target.clone(),
            });
        }
        if let TypeRef::Named { name, args } = target
            && args.is_empty()
            && let Ok(decl) = self.env.types.possrep(name)
        {
            if arg.ty != decl.rep {
                return Err(type_err(format!("cannot cast to `{name}`")));
            }
            if let Some(constraint) = decl.constraint.clone() {
                self.run_constraint(name, &constraint, arg.clone(), depth)?;
            }
            return Ok(Typed {
                value: Value::Nominal {
                    type_id: decl.type_id,
                    rep: Box::new(arg.value),
                },
                ty: target.clone(),
            });
        }
        let value = cast_scalar(&arg, target)?;
        Ok(Typed {
            value,
            ty: target.clone(),
        })
    }

    fn eval_construct(
        &mut self,
        row: &Row<'_>,
        type_id: u32,
        variant_ord: u32,
        fields: &[BoundScalar],
        depth: u32,
    ) -> Result<Typed> {
        let mut stored = Vec::with_capacity(fields.len());
        for field in fields {
            stored.push(self.eval_scalar(row, field, depth)?.value);
        }
        let value = Value::Sum {
            type_id,
            variant_ord,
            fields: stored.into(),
        };
        check_nesting(&value)?;
        let ty = self
            .env
            .types
            .ids
            .get(&type_id)
            .cloned()
            .ok_or_else(|| type_err("unknown type id"))?;
        let typed = Typed {
            value,
            ty: ty.clone(),
        };
        let constraint = self
            .env
            .types
            .instantiation(&ty)
            .and_then(|inst| inst.constraint.clone());
        if let Some(constraint) = constraint {
            let TypeRef::Named { name, .. } = &ty else {
                return Err(internal("sum type"));
            };
            let name = name.clone();
            self.run_constraint(&name, &constraint, typed.clone(), depth)?;
        }
        Ok(typed)
    }

    fn eval_case_scalar(
        &mut self,
        row: &Row<'_>,
        scrutinee: &BoundScalar,
        arms: &[BoundCaseArm],
        depth: u32,
    ) -> Result<Typed> {
        let scrutinee = self.eval_scalar(row, scrutinee, depth)?;
        let Some((index, binders)) = self.select(row, &scrutinee, arms, depth)? else {
            return Err(Error::new(
                ErrorKind::Internal("case fell through"),
                "CASE matched no arm",
            ));
        };
        let arm_row = Row {
            heading: row.heading,
            tuple: row.tuple,
            binders: &binders,
        };
        match &arms[index].body {
            BoundCaseBody::Scalar(expr) => self.eval_scalar(&arm_row, expr, depth),
            BoundCaseBody::Bool(_) => Err(type_err("scalar CASE arm has a boolean body")),
        }
    }

    fn eval_bool(&mut self, row: &Row<'_>, expr: &BoundBool, depth: u32) -> Result<bool> {
        let depth = deepen(depth)?;
        match expr {
            BoundBool::Lit(value) => Ok(*value),
            BoundBool::Not(inner) => Ok(!self.eval_bool(row, inner, depth)?),
            BoundBool::And(left, right) => {
                if !self.eval_bool(row, left, depth)? {
                    return Ok(false);
                }
                self.eval_bool(row, right, depth)
            }
            BoundBool::Or(left, right) => {
                if self.eval_bool(row, left, depth)? {
                    return Ok(true);
                }
                self.eval_bool(row, right, depth)
            }
            BoundBool::Cmp(left, op, right) => {
                let left = self.eval_scalar(row, left, depth)?;
                let right = self.eval_scalar(row, right, depth)?;
                let order = cmp_value(self.env, &left.ty, &left.value, &right.ty, &right.value)?;
                Ok(apply_cmp(*op, order))
            }
            BoundBool::RelCmp(left, op, right) => {
                let left = self.eval_nested(row, left, depth)?;
                let right = self.eval_nested(row, right, depth)?;
                eval_relcmp(&left, *op, &right)
            }
            BoundBool::Exists(inner) => {
                if let Some(hit) = self.ask_exists(row, inner)? {
                    return Ok(hit);
                }
                Ok(!self.eval_nested(row, inner, depth)?.is_empty())
            }
            BoundBool::StartsWith(left, right) => {
                let left = self.eval_scalar(row, left, depth)?;
                let right = self.eval_scalar(row, right, depth)?;
                starts_with(&left.value, &right.value)
            }
            BoundBool::Is {
                scrutinee,
                type_id,
                variant_ord,
            } => {
                let scrutinee = self.eval_scalar(row, scrutinee, depth)?;
                let Value::Sum {
                    type_id: actual,
                    variant_ord: ord,
                    ..
                } = scrutinee.value
                else {
                    return Err(type_err("sum value does not match its type"));
                };
                if actual != *type_id {
                    return Err(type_err("sum value does not match its type"));
                }
                Ok(ord == *variant_ord)
            }
            BoundBool::Case { scrutinee, arms } => {
                let scrutinee = self.eval_scalar(row, scrutinee, depth)?;
                let Some((index, binders)) = self.select(row, &scrutinee, arms, depth)? else {
                    return Err(Error::new(
                        ErrorKind::Internal("case fell through"),
                        "CASE matched no arm",
                    ));
                };
                let arm_row = Row {
                    heading: row.heading,
                    tuple: row.tuple,
                    binders: &binders,
                };
                match &arms[index].body {
                    BoundCaseBody::Bool(expr) => self.eval_bool(&arm_row, expr, depth),
                    BoundCaseBody::Scalar(_) => Err(type_err("boolean CASE arm has a scalar body")),
                }
            }
        }
    }

    fn select(
        &mut self,
        row: &Row<'_>,
        scrutinee: &Typed,
        arms: &[BoundCaseArm],
        depth: u32,
    ) -> Result<Option<(usize, Vec<Typed>)>> {
        for (index, arm) in arms.iter().enumerate() {
            let mut slots: Vec<Option<Typed>> = row.binders.iter().cloned().map(Some).collect();
            if !match_pattern(
                self.env,
                &scrutinee.ty,
                &scrutinee.value,
                &arm.pattern,
                &mut slots,
            )? {
                continue;
            }
            let binders = slots
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| internal("binder"))?;
            if let Some(guard) = &arm.guard {
                let guard_row = Row {
                    heading: row.heading,
                    tuple: row.tuple,
                    binders: &binders,
                };
                if !self.eval_bool(&guard_row, guard, depth)? {
                    continue;
                }
            }
            return Ok(Some((index, binders)));
        }
        Ok(None)
    }

    fn run_constraint(
        &mut self,
        name: &Ident,
        constraint: &BoolExpr,
        value: Typed,
        depth: u32,
    ) -> Result<()> {
        let bound = bind_constraint(&mut self.env.types, &value.ty, constraint)?;
        let binders = [value];
        let row = Row {
            heading: None,
            tuple: None,
            binders: &binders,
        };
        if self.eval_bool(&row, &bound, depth)? {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::Constraint {
                    name: name.as_str().to_owned(),
                    kind: ConstraintKind::Type,
                },
                format!("type constraint `{name}` rejected the value"),
            ))
        }
    }

    fn stage_statement(&mut self, op: &Op) -> Result<Vec<(RelId, RelationValue)>> {
        match &op.kind {
            OpKind::MultiWrite { arms } => {
                let mut staged = Vec::with_capacity(arms.len());
                for arm in arms {
                    staged.push(self.stage_write(arm, 0)?);
                }
                Ok(staged)
            }
            _ => Ok(vec![self.stage_write(op, 0)?]),
        }
    }

    fn stage_write(&mut self, op: &Op, depth: u32) -> Result<(RelId, RelationValue)> {
        let depth = deepen(depth)?;
        match &op.kind {
            OpKind::DeltaInsert { rel, input } => {
                let old = self.stored(*rel)?;
                let extra = self.eval_op(input, depth)?;
                let mut rows: Vec<Tuple> = old.iter().cloned().collect();
                for tuple in extra.iter() {
                    let aligned = align_tuple(extra.heading(), tuple, &op.heading)?;
                    if rows.contains(&aligned) {
                        return Err(key_conflict());
                    }
                    rows.push(aligned);
                }
                self.finished(*rel, &op.heading, rows)
            }
            OpKind::DeltaUnion { rel, input } => {
                let old = self.stored(*rel)?;
                let extra = self.eval_op(input, depth)?;
                let mut rows: Vec<Tuple> = old.iter().cloned().collect();
                for tuple in extra.iter() {
                    rows.push(align_tuple(extra.heading(), tuple, &op.heading)?);
                }
                self.finished(*rel, &op.heading, rows)
            }
            OpKind::DeltaMinus { rel, input } => {
                let old = self.stored(*rel)?;
                let extra = self.eval_op(input, depth)?;
                let removed: BTreeSet<Tuple> = extra
                    .iter()
                    .map(|tuple| align_tuple(extra.heading(), tuple, &op.heading))
                    .collect::<Result<_>>()?;
                let rows = old
                    .iter()
                    .filter(|tuple| !removed.contains(tuple))
                    .cloned()
                    .collect();
                self.finished(*rel, &op.heading, rows)
            }
            OpKind::Replace { rel, input } => {
                let relation = self.eval_op(input, depth)?;
                let mut rows = Vec::new();
                for tuple in relation.iter() {
                    rows.push(align_tuple(relation.heading(), tuple, &op.heading)?);
                }
                self.finished(*rel, &op.heading, rows)
            }
            OpKind::DeltaDelete { rel, pred } => {
                let old = self.stored(*rel)?;
                let mut rows = Vec::new();
                for tuple in old.iter() {
                    let row = Row {
                        heading: Some(old.heading()),
                        tuple: Some(tuple),
                        binders: &[],
                    };
                    if !self.eval_bool(&row, pred, depth)? {
                        rows.push(tuple.clone());
                    }
                }
                self.finished(*rel, &op.heading, rows)
            }
            OpKind::DeltaUpdate { rel, pred, sets } => {
                let old = self.stored(*rel)?;
                let mut rows = Vec::new();
                for tuple in old.iter() {
                    let row = Row {
                        heading: Some(old.heading()),
                        tuple: Some(tuple),
                        binders: &[],
                    };
                    if self.eval_bool(&row, pred, depth)? {
                        rows.push(self.updated_tuple(&row, tuple, sets, depth)?);
                    } else {
                        rows.push(tuple.clone());
                    }
                }
                self.finished(*rel, &op.heading, rows)
            }
            _ => Err(internal("write")),
        }
    }

    fn updated_tuple(
        &mut self,
        row: &Row<'_>,
        tuple: &Tuple,
        sets: &[(u16, BoundScalar)],
        depth: u32,
    ) -> Result<Tuple> {
        let mut pending = Vec::with_capacity(sets.len());
        for (ordinal, scalar) in sets {
            pending.push((*ordinal, self.eval_scalar(row, scalar, depth)?.value));
        }
        let mut values = tuple.values().to_vec();
        for (ordinal, value) in pending {
            let slot = values
                .get_mut(usize::from(ordinal))
                .ok_or_else(|| internal("update ordinal"))?;
            *slot = value;
        }
        Ok(Tuple::new(values))
    }

    fn eval_op(&mut self, op: &Op, depth: u32) -> Result<RelationValue> {
        self.eval_bound(&as_bound(op)?, depth)
    }

    fn eval_top(&mut self, bound: &Bound, depth: u32) -> Result<RelationValue> {
        let BoundKind::Top {
            input,
            from,
            to,
            by,
            ord,
        } = &bound.kind
        else {
            return Err(internal("top"));
        };
        let relation = self.eval_bound(input, depth)?;
        let start = self.top_bound(from, depth)?;
        let end = self.top_bound(to, depth)?;
        if start > end {
            return Err(type_err("TOP bounds must satisfy 0 <= n <= m"));
        }
        let mut rows: Vec<Tuple> = relation.iter().cloned().collect();
        for tuple in &rows {
            if by
                .iter()
                .any(|ordinal| usize::from(*ordinal) >= tuple.len())
            {
                return Err(internal("ordinal"));
            }
        }
        rows.sort_by(|left, right| cmp_top(left, right, by));
        let from_index = usize::try_from(start).unwrap_or(usize::MAX);
        let to_index = usize::try_from(end).unwrap_or(usize::MAX);
        if from_index >= rows.len() || from_index >= to_index {
            return RelationValue::try_new(bound.heading.clone(), Vec::new());
        }
        let last = to_index.min(rows.len());
        let mut out = Vec::new();
        for (offset, tuple) in rows[from_index..last].iter().enumerate() {
            let position = start
                .checked_add(u64::try_from(offset).map_err(|_| internal("top"))?)
                .and_then(|value| value.checked_add(1))
                .ok_or_else(|| internal("top"))?;
            out.push(with_position(tuple, position, *ord)?);
        }
        RelationValue::try_new(bound.heading.clone(), out)
    }

    fn top_bound(&mut self, expr: &BoundScalar, depth: u32) -> Result<u64> {
        let row = Row::closed();
        match self.eval_scalar(&row, expr, depth)?.value {
            Value::Int(value) if value >= 0 => u64::try_from(value).map_err(|_| internal("top")),
            Value::Int(_) => Err(type_err("TOP bounds must satisfy 0 <= n <= m")),
            _ => Err(type_err("TOP bound must be an integer")),
        }
    }

    fn stored(&self, rel: RelId) -> Result<RelationValue> {
        self.rels
            .get(&rel)
            .cloned()
            .ok_or_else(|| internal("relation"))
    }

    fn finished(
        &self,
        rel: RelId,
        heading: &Heading,
        rows: Vec<Tuple>,
    ) -> Result<(RelId, RelationValue)> {
        Ok((rel, RelationValue::try_new(heading.clone(), rows)?))
    }
}

fn match_pattern(
    env: &Env,
    ty: &TypeRef,
    value: &Value,
    pat: &BoundPattern,
    binders: &mut Vec<Option<Typed>>,
) -> Result<bool> {
    match pat {
        BoundPattern::Wild => Ok(true),
        BoundPattern::Bind(slot) => {
            place(
                binders,
                *slot,
                Typed {
                    value: value.clone(),
                    ty: ty.clone(),
                },
            )?;
            Ok(true)
        }
        BoundPattern::Variant {
            variant_ord,
            fields,
        } => {
            let spec = {
                let inst = env
                    .types
                    .instantiation(ty)
                    .ok_or_else(|| type_err("sum type is not instantiated"))?;
                let Value::Sum {
                    type_id,
                    variant_ord: actual,
                    ..
                } = value
                else {
                    return Err(type_err("sum value does not match its type"));
                };
                if *type_id != inst.type_id {
                    return Err(type_err("sum value does not match its type"));
                }
                if actual != variant_ord {
                    return Ok(false);
                }
                inst.variants
                    .get(*variant_ord as usize)
                    .cloned()
                    .ok_or_else(|| type_err("variant ordinal is not defined"))?
            };
            let Value::Sum { fields: values, .. } = value else {
                return Err(type_err("sum value does not match its type"));
            };
            for field in fields {
                let index = usize::from(field.ordinal);
                let Some((_, field_ty)) = spec.fields.get(index) else {
                    return Err(internal("pattern field"));
                };
                let Some(field_value) = values.get(index) else {
                    return Err(type_err("sum value does not match its type"));
                };
                if !match_pattern(env, field_ty, field_value, &field.pat, binders)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        BoundPattern::Tuple(fields) => {
            let TypeRef::Tuple(heading) = ty else {
                return Err(type_err("tuple pattern expects a tuple"));
            };
            let Value::Tuple(tuple) = value else {
                return Err(type_err("tuple value does not match its type"));
            };
            for field in fields {
                let field_ty = ty_at(heading, field.ordinal)?.clone();
                let field_value = slot_at(tuple, field.ordinal)?.clone();
                if !match_pattern(env, &field_ty, &field_value, &field.pat, binders)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }
}

fn place(binders: &mut Vec<Option<Typed>>, slot: u16, typed: Typed) -> Result<()> {
    let index = usize::from(slot);
    if binders.len() <= index {
        binders.resize(index + 1, None);
    }
    binders[index] = Some(typed);
    Ok(())
}

#[derive(Clone, Copy)]
enum SetOp {
    Union,
    Minus,
    Intersect,
}

fn pairs_agree(
    env: &Env,
    left_h: &Heading,
    left_t: &Tuple,
    right_h: &Heading,
    right_t: &Tuple,
    on: &[(u16, u16)],
) -> Result<bool> {
    for &(left_ord, right_ord) in on {
        let order = cmp_value(
            env,
            ty_at(left_h, left_ord)?,
            slot_at(left_t, left_ord)?,
            ty_at(right_h, right_ord)?,
            slot_at(right_t, right_ord)?,
        )?;
        if order != Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

fn keep_ords(heading: &Heading, packed: &[u16]) -> Vec<u16> {
    heading
        .attrs()
        .iter()
        .map(|attr| attr.ordinal)
        .filter(|ord| !packed.contains(ord))
        .collect()
}

fn heading_ords(heading: &Heading, ords: &[u16]) -> Result<Heading> {
    let mut attrs = Vec::with_capacity(ords.len());
    for &ord in ords {
        let attr = heading
            .attrs()
            .get(usize::from(ord))
            .ok_or_else(|| internal("ordinal"))?;
        attrs.push((attr.name.clone(), attr.ty.clone()));
    }
    Heading::try_new(attrs)
}

fn nested_type(heading: &Heading, ordinal: u16, relation: bool) -> Result<(Ident, Heading)> {
    let attr = heading
        .attrs()
        .get(usize::from(ordinal))
        .ok_or_else(|| internal("ordinal"))?;
    let nested = match &attr.ty {
        TypeRef::Relation(inner) if relation => inner.clone(),
        TypeRef::Tuple(inner) if !relation => inner.clone(),
        _ => {
            return Err(type_err(format!(
                "`{}` is not a {} value",
                attr.name,
                if relation { "relation" } else { "tuple" }
            )));
        }
    };
    Ok((attr.name.clone(), nested))
}

fn taken(tuple: &Tuple, ordinals: &[u16]) -> Result<Vec<Value>> {
    let mut values = Vec::with_capacity(ordinals.len());
    for &ord in ordinals {
        values.push(slot_at(tuple, ord)?.clone());
    }
    Ok(values)
}

fn slot_at(tuple: &Tuple, ordinal: u16) -> Result<&Value> {
    tuple
        .values()
        .get(usize::from(ordinal))
        .ok_or_else(|| internal("tuple shorter than its heading"))
}

fn ty_at(heading: &Heading, ordinal: u16) -> Result<&TypeRef> {
    heading
        .attrs()
        .get(usize::from(ordinal))
        .map(|attr| &attr.ty)
        .ok_or_else(|| internal("ordinal"))
}

fn splice(outer: &Tuple, pos: usize, inner: &Tuple) -> Result<Tuple> {
    let mut values = Vec::new();
    let mut replaced = false;
    for (index, value) in outer.values().iter().enumerate() {
        if index == pos {
            values.extend(inner.values().iter().cloned());
            replaced = true;
        } else {
            values.push(value.clone());
        }
    }
    if !replaced {
        return Err(internal("tuple shorter than its heading"));
    }
    Ok(Tuple::new(values))
}

fn bucket(relation: &RelationValue, key_ords: &[u16]) -> Result<BTreeMap<Tuple, Vec<Tuple>>> {
    let mut groups: BTreeMap<Tuple, Vec<Tuple>> = BTreeMap::new();
    for tuple in relation.iter() {
        let key = Tuple::new(taken(tuple, key_ords)?);
        groups.entry(key).or_default().push(tuple.clone());
    }
    Ok(groups)
}

fn lit_typed(value: &Value) -> Result<Typed> {
    let ty = match value {
        Value::Bool(_) => builtin("Bool"),
        Value::Int(_) => builtin("Int"),
        Value::Text(_) => builtin("Text"),
        Value::Bytes(_) => builtin("Bytes"),
        Value::Dec {
            precision, scale, ..
        } => TypeRef::dec(*precision, *scale)?,
        _ => return Err(internal("literal")),
    };
    Ok(Typed {
        value: value.clone(),
        ty,
    })
}

fn starts_with(value: &Value, prefix: &Value) -> Result<bool> {
    match (value, prefix) {
        (Value::Text(value), Value::Text(prefix)) => {
            Ok(value.as_bytes().starts_with(prefix.as_bytes()))
        }
        (Value::Bytes(value), Value::Bytes(prefix)) => Ok(value.starts_with(prefix.as_slice())),
        _ => Err(type_err("STARTS_WITH expects Text or Bytes")),
    }
}

fn eval_relcmp(left: &RelationValue, op: RelCmpOp, right: &RelationValue) -> Result<bool> {
    if left.heading() != right.heading() {
        return Err(type_err(
            "relation comparison operands have different headings",
        ));
    }
    let equal = left == right;
    let subset = relation_subset(left, right)?;
    let superset = relation_subset(right, left)?;
    Ok(match op {
        RelCmpOp::Eq => equal,
        RelCmpOp::Ne => !equal,
        RelCmpOp::SubsetEq => subset,
        RelCmpOp::Subset => subset && !equal,
        RelCmpOp::SupersetEq => superset,
        RelCmpOp::Superset => superset && !equal,
    })
}

fn relation_subset(left: &RelationValue, right: &RelationValue) -> Result<bool> {
    for tuple in left.iter() {
        let mut found = false;
        for other in right.iter() {
            let aligned = align_tuple(right.heading(), other, left.heading())?;
            if &aligned == tuple {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}

fn cmp_value(
    env: &Env,
    left_ty: &TypeRef,
    left: &Value,
    right_ty: &TypeRef,
    right: &Value,
) -> Result<Ordering> {
    if left_ty != right_ty {
        return Err(type_err("comparison operands have different types"));
    }
    cmp_same(env, left_ty, left, right_ty, right)
}

fn cmp_same(
    env: &Env,
    left_ty: &TypeRef,
    left: &Value,
    right_ty: &TypeRef,
    right: &Value,
) -> Result<Ordering> {
    match (left_ty, left, right) {
        (TypeRef::Named { name, args }, Value::Bool(a), Value::Bool(b))
            if args.is_empty() && name.as_str() == "Bool" =>
        {
            Ok(a.cmp(b))
        }
        (TypeRef::Named { name, args }, Value::Int(a), Value::Int(b))
            if args.is_empty() && name.as_str() == "Int" =>
        {
            Ok(a.cmp(b))
        }
        (TypeRef::Named { name, args }, Value::Text(a), Value::Text(b))
            if args.is_empty() && name.as_str() == "Text" =>
        {
            Ok(a.cmp(b))
        }
        (TypeRef::Named { name, args }, Value::Bytes(a), Value::Bytes(b))
            if args.is_empty() && name.as_str() == "Bytes" =>
        {
            Ok(a.cmp(b))
        }
        (
            TypeRef::Dec { precision, scale },
            Value::Dec {
                minor: left_minor,
                precision: left_precision,
                scale: left_scale,
            },
            Value::Dec {
                minor: right_minor,
                precision: right_precision,
                scale: right_scale,
            },
        ) if left_precision == precision
            && right_precision == precision
            && left_scale == scale
            && right_scale == scale =>
        {
            Ok(left_minor.cmp(right_minor))
        }
        (TypeRef::Tuple(left_heading), Value::Tuple(left), Value::Tuple(right)) => {
            let TypeRef::Tuple(right_heading) = right_ty else {
                return Err(internal("tuple type"));
            };
            cmp_tuples(env, left_heading, left, right_heading, right)
        }
        (TypeRef::Relation(expected), Value::Relation(left), Value::Relation(right)) => {
            if left.heading() != expected || right.heading() != expected {
                return Err(type_err("relation value does not match its type"));
            }
            Ok(left.cmp(right))
        }
        (
            TypeRef::Named { name, args },
            Value::Nominal {
                type_id: left_id,
                rep: left_rep,
            },
            Value::Nominal {
                type_id: right_id,
                rep: right_rep,
            },
        ) if args.is_empty() => cmp_nominal(env, name, *left_id, left_rep, *right_id, right_rep),
        (TypeRef::Named { .. }, Value::Sum { .. }, Value::Sum { .. }) => {
            cmp_sums(env, left_ty, left, right)
        }
        _ => Err(type_err("value does not match its type")),
    }
}

fn cmp_tuples(
    env: &Env,
    left_h: &Heading,
    left: &Tuple,
    right_h: &Heading,
    right: &Tuple,
) -> Result<Ordering> {
    let mut names: Vec<&Ident> = left_h.attrs().iter().map(|attr| &attr.name).collect();
    names.sort();
    for name in names {
        let left_ty = attr_ty(left_h, name)?;
        let right_ty = attr_ty(right_h, name)?;
        let order = cmp_value(
            env,
            left_ty,
            slot(left_h, left, name)?,
            right_ty,
            slot(right_h, right, name)?,
        )?;
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

fn cmp_nominal(
    env: &Env,
    name: &Ident,
    left_id: u32,
    left: &Value,
    right_id: u32,
    right: &Value,
) -> Result<Ordering> {
    let decl = env
        .types
        .possrep(name)
        .map_err(|_| type_err("value does not match its type"))?;
    if left_id != decl.type_id || right_id != decl.type_id {
        return Err(type_err("possrep value does not match its type"));
    }
    cmp_value(env, &decl.rep, left, &decl.rep, right)
}

fn cmp_sums(env: &Env, ty: &TypeRef, left: &Value, right: &Value) -> Result<Ordering> {
    let (
        Value::Sum {
            type_id: left_id,
            variant_ord: left_ord,
            fields: left_fields,
        },
        Value::Sum {
            type_id: right_id,
            variant_ord: right_ord,
            fields: right_fields,
        },
    ) = (left, right)
    else {
        return Err(type_err("sum value does not match its type"));
    };
    let spec = {
        let inst = env
            .types
            .instantiation(ty)
            .ok_or_else(|| type_err("sum type is not instantiated"))?;
        if *left_id != inst.type_id || *right_id != inst.type_id {
            return Err(type_err("sum value does not match its type"));
        }
        let order = left_ord.cmp(right_ord);
        if order != Ordering::Equal {
            return Ok(order);
        }
        let Some(spec) = inst.variants.get(*left_ord as usize) else {
            return Err(type_err("variant ordinal is not defined"));
        };
        if left_fields.len() != spec.fields.len() || right_fields.len() != spec.fields.len() {
            return Err(type_err("sum value does not match its type"));
        }
        spec.clone()
    };
    for (index, (_, field_ty)) in spec.fields.iter().enumerate() {
        let order = cmp_value(
            env,
            field_ty,
            &left_fields[index],
            field_ty,
            &right_fields[index],
        )?;
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

fn apply_cmp(op: CmpOp, order: Ordering) -> bool {
    match op {
        CmpOp::Eq => order == Ordering::Equal,
        CmpOp::Ne => order != Ordering::Equal,
        CmpOp::Lt => order == Ordering::Less,
        CmpOp::Le => order != Ordering::Greater,
        CmpOp::Gt => order == Ordering::Greater,
        CmpOp::Ge => order != Ordering::Less,
    }
}

fn eval_unary(op: &UnaryOp, typed: Typed) -> Result<Typed> {
    let UnaryOp::Neg = op;
    let value = match typed.value {
        Value::Int(value) => Value::Int(
            value
                .checked_neg()
                .ok_or_else(|| arith("integer overflow"))?,
        ),
        Value::Dec {
            minor,
            precision,
            scale,
        } => {
            let minor = minor
                .checked_neg()
                .ok_or_else(|| arith("decimal overflow"))?;
            dec_value(minor, precision, scale)?
        }
        _ => return Err(type_err("unary minus expects Int or Dec")),
    };
    Ok(Typed {
        value,
        ty: typed.ty,
    })
}

fn eval_binary(op: BinOp, left: Typed, right: Typed) -> Result<Typed> {
    if left.ty != right.ty {
        return Err(type_err("arithmetic operands have different types"));
    }
    let value = match op {
        BinOp::Concat => match (&left.value, &right.value) {
            (Value::Text(left), Value::Text(right)) => concat_text(left, right)?,
            _ => return Err(type_err("concatenation expects Text")),
        },
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => match (&left.value, &right.value) {
            (Value::Int(left_value), Value::Int(right_value)) => {
                Value::Int(int_arith(op, *left_value, *right_value)?)
            }
            (
                Value::Dec {
                    minor: left_minor,
                    precision,
                    scale,
                },
                Value::Dec {
                    minor: right_minor,
                    precision: right_precision,
                    scale: right_scale,
                },
            ) if precision == right_precision && scale == right_scale => {
                dec_arith(op, *left_minor, *right_minor, *precision, *scale)?
            }
            _ => return Err(type_err("arithmetic expects Int or Dec")),
        },
    };
    Ok(Typed { value, ty: left.ty })
}

fn int_arith(op: BinOp, left: i64, right: i64) -> Result<i64> {
    let value = match op {
        BinOp::Add => left.checked_add(right),
        BinOp::Sub => left.checked_sub(right),
        BinOp::Mul => left.checked_mul(right),
        BinOp::Div => {
            if right == 0 {
                return Err(arith("division by zero"));
            }
            left.checked_div(right)
        }
        BinOp::Concat => None,
    };
    value.ok_or_else(|| arith("integer overflow"))
}

fn dec_arith(op: BinOp, left: i128, right: i128, precision: u8, scale: u8) -> Result<Value> {
    let minor = match op {
        BinOp::Add => left
            .checked_add(right)
            .ok_or_else(|| arith("decimal overflow"))?,
        BinOp::Sub => left
            .checked_sub(right)
            .ok_or_else(|| arith("decimal overflow"))?,
        BinOp::Mul => {
            let product = left
                .checked_mul(right)
                .ok_or_else(|| arith("decimal overflow"))?;
            let factor = pow10(scale)?;
            if factor == 0 || product % factor != 0 {
                return Err(arith("decimal product does not fit the scale"));
            }
            product / factor
        }
        BinOp::Div => {
            if right == 0 {
                return Err(arith("division by zero"));
            }
            let numer = left
                .checked_mul(pow10(scale)?)
                .ok_or_else(|| arith("decimal overflow"))?;
            if numer % right != 0 {
                return Err(arith("inexact decimal division"));
            }
            numer / right
        }
        BinOp::Concat => return Err(internal("concat")),
    };
    dec_value(minor, precision, scale)
}

fn cast_scalar(value: &Typed, target: &TypeRef) -> Result<Value> {
    match (&value.value, target) {
        (Value::Int(int), TypeRef::Dec { precision, scale }) => {
            let minor = i128::from(*int)
                .checked_mul(pow10(*scale)?)
                .ok_or_else(|| arith("decimal overflow"))?;
            dec_value(minor, *precision, *scale)
        }
        (Value::Dec { minor, scale, .. }, TypeRef::Named { name, args })
            if args.is_empty() && name.as_str() == "Int" =>
        {
            let factor = pow10(*scale)?;
            if *minor % factor != 0 {
                return Err(arith("inexact decimal cast"));
            }
            let whole = i64::try_from(*minor / factor).map_err(|_| arith("integer overflow"))?;
            Ok(Value::Int(whole))
        }
        (
            Value::Dec {
                minor,
                scale: from_scale,
                ..
            },
            TypeRef::Dec { precision, scale },
        ) => {
            let minor = rescale(*minor, *from_scale, *scale)?;
            dec_value(minor, *precision, *scale)
        }
        _ => Err(type_err("cast is not exact")),
    }
}

fn type_of_value(env: &Env, value: &Value) -> Result<TypeRef> {
    match value {
        Value::Bool(_) => Ok(builtin("Bool")),
        Value::Int(_) => Ok(builtin("Int")),
        Value::Text(_) => Ok(builtin("Text")),
        Value::Bytes(_) => Ok(builtin("Bytes")),
        Value::Dec {
            precision, scale, ..
        } => TypeRef::dec(*precision, *scale),
        Value::Nominal { type_id, .. } | Value::Sum { type_id, .. } => env
            .types
            .ids
            .get(type_id)
            .cloned()
            .ok_or_else(|| type_err("unknown type id")),
        Value::Tuple(_) => Err(type_err("a tuple parameter has no heading")),
        Value::Relation(_) => Err(type_err("a relation parameter has no heading")),
    }
}

fn check_nesting(value: &Value) -> Result<()> {
    let nesting = value_depth(value);
    if nesting > MAX_VALUE_NESTING {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::Depth),
            format!("value is nested {nesting} deep; the maximum is {MAX_VALUE_NESTING}"),
        ));
    }
    Ok(())
}

fn value_depth(value: &Value) -> u32 {
    match value {
        // Nominal is depth 0. The codec recurses into the representation; this oracle does not.
        Value::Bool(_)
        | Value::Int(_)
        | Value::Dec { .. }
        | Value::Text(_)
        | Value::Bytes(_)
        | Value::Nominal { .. } => 0,
        Value::Tuple(tuple) => 1 + max_u32(tuple.values().iter().map(value_depth)),
        Value::Relation(relation) => {
            1 + max_u32(
                relation
                    .iter()
                    .flat_map(|tuple| tuple.values())
                    .map(value_depth),
            )
        }
        Value::Sum { fields, .. } => 1 + max_u32(fields.iter().map(value_depth)),
    }
}

fn max_u32(values: impl Iterator<Item = u32>) -> u32 {
    let mut max = 0;
    for value in values {
        if value > max {
            max = value;
        }
    }
    max
}

fn dec_value(minor: i128, precision: u8, scale: u8) -> Result<Value> {
    let _ = TypeRef::dec(precision, scale)?;
    let limit = pow10(precision)?;
    let magnitude = minor
        .checked_abs()
        .ok_or_else(|| arith("decimal overflow"))?;
    if magnitude >= limit {
        return Err(arith("decimal overflow"));
    }
    Ok(Value::Dec {
        minor,
        precision,
        scale,
    })
}

fn rescale(minor: i128, from: u8, to: u8) -> Result<i128> {
    if to >= from {
        minor
            .checked_mul(pow10(to - from)?)
            .ok_or_else(|| arith("decimal overflow"))
    } else {
        let factor = pow10(from - to)?;
        if minor % factor != 0 {
            return Err(arith("inexact decimal cast"));
        }
        Ok(minor / factor)
    }
}

fn pow10(scale: u8) -> Result<i128> {
    10i128.checked_pow(u32::from(scale)).ok_or_else(|| {
        Error::new(
            ErrorKind::Internal("dec scale"),
            "10^scale did not fit in i128",
        )
    })
}

fn concat_text(left: &str, right: &str) -> Result<Value> {
    let bytes = left.len().saturating_add(right.len());
    if bytes > MAX_TUPLE_BYTES {
        return Err(Error::new(
            ErrorKind::TupleTooLarge { bytes },
            format!("concatenation is {bytes} bytes; the tuple budget is {MAX_TUPLE_BYTES}"),
        ));
    }
    let mut text = String::with_capacity(bytes);
    text.push_str(left);
    text.push_str(right);
    Ok(Value::Text(text))
}

fn builtin(name: &'static str) -> TypeRef {
    TypeRef::named(Ident::builtin(name))
}

fn as_bound(op: &Op) -> Result<Bound> {
    Ok(Bound {
        heading: op.heading.clone(),
        keys: op.keys.clone(),
        kind: as_bound_kind(&op.kind)?,
    })
}

fn as_bound_kind(kind: &OpKind) -> Result<BoundKind> {
    Ok(match kind {
        OpKind::Get { rel } => BoundKind::Get { rel: *rel },
        OpKind::Literal { rows } => BoundKind::Literal { rows: rows.clone() },
        OpKind::Dee => BoundKind::Dee,
        OpKind::Dum => BoundKind::Dum,
        OpKind::Let { value, body } => BoundKind::Let {
            value: Box::new(as_bound(value)?),
            body: Box::new(as_bound(body)?),
        },
        OpKind::WithRef { slot } => BoundKind::WithRef { slot: *slot },
        OpKind::Project { input, keep } => BoundKind::Project {
            input: Box::new(as_bound(input)?),
            keep: keep.clone(),
        },
        OpKind::Restrict { input, pred } => BoundKind::Restrict {
            input: Box::new(as_bound(input)?),
            pred: pred.clone(),
        },
        OpKind::Rename { input } => BoundKind::Rename {
            input: Box::new(as_bound(input)?),
        },
        OpKind::Join { left, right, on } => BoundKind::Join {
            left: Box::new(as_bound(left)?),
            right: Box::new(as_bound(right)?),
            on: on.clone(),
        },
        OpKind::Times { left, right } => BoundKind::Times {
            left: Box::new(as_bound(left)?),
            right: Box::new(as_bound(right)?),
        },
        OpKind::Union(left, right) => {
            BoundKind::Union(Box::new(as_bound(left)?), Box::new(as_bound(right)?))
        }
        OpKind::Minus(left, right) => {
            BoundKind::Minus(Box::new(as_bound(left)?), Box::new(as_bound(right)?))
        }
        OpKind::Intersect(left, right) => {
            BoundKind::Intersect(Box::new(as_bound(left)?), Box::new(as_bound(right)?))
        }
        OpKind::Matching { left, right, on } => BoundKind::Matching {
            left: Box::new(as_bound(left)?),
            right: Box::new(as_bound(right)?),
            on: on.clone(),
        },
        OpKind::NotMatching { left, right, on } => BoundKind::NotMatching {
            left: Box::new(as_bound(left)?),
            right: Box::new(as_bound(right)?),
            on: on.clone(),
        },
        OpKind::Extend { input, items } => BoundKind::Extend {
            input: Box::new(as_bound(input)?),
            items: items.clone(),
        },
        OpKind::Summarize { input, group, aggs } => BoundKind::Summarize {
            input: Box::new(as_bound(input)?),
            group: group.clone(),
            aggs: aggs.clone(),
        },
        OpKind::Group { input, cols } => BoundKind::Group {
            input: Box::new(as_bound(input)?),
            cols: cols.clone(),
        },
        OpKind::TClose { input, from, to } => BoundKind::TClose {
            input: Box::new(as_bound(input)?),
            from: *from,
            to: *to,
        },
        OpKind::Ungroup { input, attr } => BoundKind::Ungroup {
            input: Box::new(as_bound(input)?),
            attr: *attr,
        },
        OpKind::Wrap { input, cols } => BoundKind::Wrap {
            input: Box::new(as_bound(input)?),
            cols: cols.clone(),
        },
        OpKind::Unwrap { input, attr } => BoundKind::Unwrap {
            input: Box::new(as_bound(input)?),
            attr: *attr,
        },
        OpKind::Top {
            input,
            from,
            to,
            by,
            ord,
        } => BoundKind::Top {
            input: Box::new(as_bound(input)?),
            from: from.clone(),
            to: to.clone(),
            by: by.clone(),
            ord: *ord,
        },
        OpKind::DeltaInsert { .. }
        | OpKind::DeltaUnion { .. }
        | OpKind::DeltaMinus { .. }
        | OpKind::DeltaDelete { .. }
        | OpKind::DeltaUpdate { .. }
        | OpKind::Replace { .. }
        | OpKind::MultiWrite { .. } => return Err(internal("write")),
    })
}

fn cmp_top(left: &Tuple, right: &Tuple, by: &[u16]) -> Ordering {
    for ordinal in by {
        let order =
            left.values()[usize::from(*ordinal)].cmp(&right.values()[usize::from(*ordinal)]);
        if order != Ordering::Equal {
            return order;
        }
    }
    left.values().cmp(right.values())
}

fn with_position(tuple: &Tuple, position: u64, ord: Option<u16>) -> Result<Tuple> {
    if ord.is_none() {
        return Ok(tuple.clone());
    }
    let position = i64::try_from(position).map_err(|_| internal("top"))?;
    let mut values = tuple.values().to_vec();
    values.push(Value::Int(position));
    Ok(Tuple::new(values))
}

fn key_conflict() -> Error {
    Error::new(
        ErrorKind::Constraint {
            name: "key".to_owned(),
            kind: ConstraintKind::Key,
        },
        "duplicate key",
    )
}

fn align_tuple(from: &Heading, tuple: &Tuple, to: &Heading) -> Result<Tuple> {
    let mut values = Vec::with_capacity(to.len());
    for attr in to.attrs() {
        values.push(slot(from, tuple, &attr.name)?.clone());
    }
    Ok(Tuple::new(values))
}

fn slot<'a>(heading: &Heading, tuple: &'a Tuple, name: &Ident) -> Result<&'a Value> {
    let attr = heading
        .get(name)
        .ok_or_else(|| internal("heading attribute"))?;
    tuple
        .values()
        .get(usize::from(attr.ordinal))
        .ok_or_else(|| internal("tuple shorter than its heading"))
}

fn attr_ty<'a>(heading: &'a Heading, name: &Ident) -> Result<&'a TypeRef> {
    heading
        .get(name)
        .map(|attr| &attr.ty)
        .ok_or_else(|| internal("heading attribute"))
}

fn deepen(depth: u32) -> Result<u32> {
    if depth >= MAX_EVAL_DEPTH {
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

fn arith(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Arithmetic, message)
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

fn empty_aggregate(func: AggFunc) -> Error {
    let name = match func {
        AggFunc::Sum => "SUM",
        AggFunc::Min => "MIN",
        AggFunc::Max => "MAX",
        AggFunc::And => "AND",
        AggFunc::Or => "OR",
        AggFunc::Count => "COUNT",
    };
    arith(format!("{name} of an empty group"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{
        AggFunc, AggItem, BinOp, BoolExpr, CaseArm, CaseBody, CmpOp, FieldPat, Pattern, RelCmpOp,
        RelExpr, ScalarExpr, Statement, UnaryOp, VariantDef,
    };
    use crate::builder::{
        self, TupleBuilder, attr, case_expr, construct, dee, dum, is_variant, lit_int, lit_text,
        param, rel, relation, type_app, type_def, union_type,
    };
    use crate::error::{ConstraintKind, ErrorKind, LimitKind};

    fn ident(name: &str) -> Ident {
        Ident::new(name).expect(name)
    }

    fn rel_ints(names: &[&str], rows: &[Vec<i64>]) -> RelationValue {
        let heading = Heading::try_new(
            names
                .iter()
                .map(|name| (ident(name), builtin("Int")))
                .collect(),
        )
        .expect("heading");
        let tuples = rows
            .iter()
            .map(|row| Tuple::new(row.iter().copied().map(Value::Int).collect::<Vec<_>>()));
        RelationValue::try_new(heading, tuples).expect("relation")
    }

    fn text_int(names: &[&str], types: &[TypeRef], rows: &[Vec<Value>]) -> RelationValue {
        let heading = Heading::try_new(
            names
                .iter()
                .zip(types.iter())
                .map(|(name, ty)| (ident(name), ty.clone()))
                .collect(),
        )
        .expect("heading");
        let tuples = rows.iter().cloned().map(Tuple::new);
        RelationValue::try_new(heading, tuples).expect("relation")
    }

    fn cell(relation: &RelationValue, name: &str) -> Value {
        let tuple = relation.iter().next().expect("row");
        let attr = relation.heading().get(&ident(name)).expect("attribute");
        tuple.values()[attr.ordinal as usize].clone()
    }

    fn define(env: &mut Env, stmt: Statement) {
        let Statement::TypeDef(def) = stmt else {
            panic!("type definition");
        };
        env.define(&def).expect("define");
    }

    fn closed_value(env: &mut Env, expr: ScalarExpr) -> Result<Value> {
        let relation = interpret(env, &dee().extend("v", expr).finish().expect("extend"))?;
        Ok(cell(&relation, "v"))
    }

    fn div(left: ScalarExpr, right: ScalarExpr) -> ScalarExpr {
        ScalarExpr::Binary {
            op: BinOp::Div,
            left: Box::new(left),
            right: Box::new(right),
        }
    }

    fn cast(expr: ScalarExpr, ty: TypeRef) -> ScalarExpr {
        ScalarExpr::Cast {
            expr: Box::new(expr),
            ty,
        }
    }

    #[test]
    fn union_minus_dee_and_projection_to_nothing() {
        let mut env = Env::new();
        let rows = rel_ints(&["a"], &[vec![1], vec![2]]);
        env.insert_rel("R", rows.clone()).expect("R");
        let united =
            interpret(&mut env, &rel("R").union(rel("R")).finish().expect("union")).expect("eval");
        assert_eq!(united, rows);
        let cleared =
            interpret(&mut env, &rel("R").minus(rel("R")).finish().expect("minus")).expect("eval");
        assert!(cleared.is_empty());
        assert_eq!(cleared.heading(), rows.heading());
        let joined =
            interpret(&mut env, &rel("R").join(dee()).finish().expect("dee")).expect("eval");
        assert_eq!(joined, rows);
        let dummed =
            interpret(&mut env, &rel("R").join(dum()).finish().expect("dum")).expect("eval");
        assert!(dummed.is_empty());
        assert_eq!(dummed.heading(), rows.heading());
        let dee = interpret(
            &mut env,
            &rel("R")
                .project(Vec::<&str>::new())
                .finish()
                .expect("project"),
        )
        .expect("eval");
        assert_eq!(dee, interpret(&mut Env::new(), &RelExpr::Dee).expect("dee"));
        env.insert_rel("E", rel_ints(&["a"], &[])).expect("E");
        let dum = interpret(
            &mut env,
            &rel("E")
                .project(Vec::<&str>::new())
                .finish()
                .expect("project"),
        )
        .expect("eval");
        assert_eq!(dum, interpret(&mut Env::new(), &RelExpr::Dum).expect("dum"));
    }

    #[test]
    fn relation_literal_evaluates_scalars_and_drops_duplicates() {
        let mut env = Env::new();
        env.set_params(vec![Value::Int(7)]);
        let query = builder::relation(vec![
            TupleBuilder::new()
                .field(
                    "a",
                    ScalarExpr::Binary {
                        op: BinOp::Add,
                        left: Box::new(lit_int(1)),
                        right: Box::new(lit_int(2)),
                    },
                )
                .field("b", param(1).expect("param")),
            TupleBuilder::new()
                .field("a", lit_int(3))
                .field("b", lit_int(7)),
            TupleBuilder::new()
                .field("a", lit_int(4))
                .field("b", lit_int(8)),
        ])
        .finish()
        .expect("literal");
        let result = interpret(&mut env, &query).expect("eval");
        assert_eq!(result, rel_ints(&["a", "b"], &[vec![3, 7], vec![4, 8]]));
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn join_restrict_and_project_suppliers() {
        let mut env = Env::new();
        env.insert_rel(
            "S",
            text_int(
                &["sno", "city", "status"],
                &[builtin("Text"), builtin("Text"), builtin("Int")],
                &[
                    vec![
                        Value::Text("S1".into()),
                        Value::Text("London".into()),
                        Value::Int(20),
                    ],
                    vec![
                        Value::Text("S2".into()),
                        Value::Text("Paris".into()),
                        Value::Int(10),
                    ],
                    vec![
                        Value::Text("S3".into()),
                        Value::Text("London".into()),
                        Value::Int(30),
                    ],
                ],
            ),
        )
        .expect("S");
        env.insert_rel(
            "SP",
            text_int(
                &["sno", "qty"],
                &[builtin("Text"), builtin("Int")],
                &[
                    vec![Value::Text("S1".into()), Value::Int(300)],
                    vec![Value::Text("S1".into()), Value::Int(200)],
                    vec![Value::Text("S2".into()), Value::Int(100)],
                    vec![Value::Text("S4".into()), Value::Int(50)],
                ],
            ),
        )
        .expect("SP");
        let query = rel("S")
            .restrict(attr("status").expect("status").ge(lit_int(20)))
            .join(rel("SP"))
            .project(["sno", "qty"])
            .finish()
            .expect("query");
        let result = interpret(&mut env, &query).expect("eval");
        assert_eq!(
            result
                .heading()
                .attrs()
                .iter()
                .map(|attr| attr.name.as_str())
                .collect::<Vec<_>>(),
            ["sno", "qty"]
        );
        let expected = text_int(
            &["sno", "qty"],
            &[builtin("Text"), builtin("Int")],
            &[
                vec![Value::Text("S1".into()), Value::Int(200)],
                vec![Value::Text("S1".into()), Value::Int(300)],
            ],
        );
        assert_eq!(result, expected);
        let err = interpret(
            &mut env,
            &rel("S").times(rel("SP")).finish().expect("times"),
        )
        .expect_err("shared");
        assert!(matches!(err.kind, ErrorKind::Type));
    }

    #[test]
    fn extend_is_simultaneous_and_a_chain_sees_the_previous_name() {
        let mut env = Env::new();
        env.insert_rel(
            "S",
            text_int(
                &["city"],
                &[builtin("Text")],
                &[vec![Value::Text("London".into())]],
            ),
        )
        .expect("S");
        let sibling = rel("S")
            .extend_all(&[("a", lit_int(1)), ("b", attr("a").expect("a"))])
            .finish()
            .expect("extend");
        let err = interpret(&mut env, &sibling).expect_err("sibling");
        assert!(matches!(err.kind, ErrorKind::Type));
        let chained = rel("S")
            .extend("a", lit_int(1))
            .extend("b", attr("a").expect("a"))
            .finish()
            .expect("chain");
        let result = interpret(&mut env, &chained).expect("eval");
        assert_eq!(cell(&result, "b"), Value::Int(1));
        let both = rel("S")
            .extend_all(&[("a", lit_int(1)), ("b", attr("city").expect("city"))])
            .finish()
            .expect("both");
        let result = interpret(&mut env, &both).expect("eval");
        assert_eq!(cell(&result, "a"), Value::Int(1));
        assert_eq!(cell(&result, "b"), Value::Text("London".into()));
    }

    #[test]
    fn matching_partitions_and_rename_swaps() {
        let mut env = Env::new();
        env.insert_rel("R", rel_ints(&["a", "b"], &[vec![1, 2], vec![3, 4]]))
            .expect("R");
        env.insert_rel("S", rel_ints(&["a", "c"], &[vec![1, 9]]))
            .expect("S");
        let union = rel("R")
            .matching(rel("S"))
            .union(rel("R").not_matching(rel("S")))
            .finish()
            .expect("union");
        assert_eq!(
            interpret(&mut env, &union).expect("eval"),
            rel_ints(&["a", "b"], &[vec![1, 2], vec![3, 4]])
        );
        let overlap = rel("R")
            .matching(rel("S"))
            .intersect(rel("R").not_matching(rel("S")))
            .finish()
            .expect("overlap");
        assert!(interpret(&mut env, &overlap).expect("eval").is_empty());
        let swapped = RelExpr::Rename {
            input: Box::new(RelExpr::Var(ident("R"))),
            map: vec![(ident("a"), ident("b")), (ident("b"), ident("a"))],
        };
        let result = interpret(&mut env, &swapped).expect("rename");
        assert_eq!(result.heading().attrs()[0].name.as_str(), "b");
        assert_eq!(result.heading().attrs()[1].name.as_str(), "a");
        assert_eq!(result, rel_ints(&["a", "b"], &[vec![2, 1], vec![4, 3]]));
        let collapsed = interpret(
            &mut env,
            &rel("R").project(["a"]).finish().expect("project"),
        )
        .expect("eval");
        assert_eq!(collapsed.len(), 2);
    }

    #[test]
    fn with_binds_the_value_in_the_body() {
        let mut env = Env::new();
        env.insert_rel("S", rel_ints(&["a"], &[vec![1], vec![5]]))
            .expect("S");
        let query = rel("S")
            .with("t", rel("t").restrict(attr("a").expect("a").ge(lit_int(5))))
            .finish()
            .expect("with");
        let result = interpret(&mut env, &query).expect("eval");
        assert_eq!(result, rel_ints(&["a"], &[vec![5]]));
    }

    #[test]
    fn arithmetic_short_circuits_and_join_still_evaluates_both_sides() {
        let mut env = Env::new();
        let expr = ScalarExpr::If {
            cond: Box::new(BoolExpr::And(
                Box::new(BoolExpr::Lit(false)),
                Box::new(BoolExpr::Cmp(
                    div(lit_int(1), lit_int(0)),
                    CmpOp::Eq,
                    lit_int(1),
                )),
            )),
            then_: Box::new(lit_int(1)),
            else_: Box::new(lit_int(0)),
        };
        assert_eq!(closed_value(&mut env, expr).expect("skip"), Value::Int(0));
        let failing = ScalarExpr::If {
            cond: Box::new(BoolExpr::Or(
                Box::new(BoolExpr::Lit(false)),
                Box::new(BoolExpr::Cmp(
                    div(lit_int(1), lit_int(0)),
                    CmpOp::Eq,
                    lit_int(1),
                )),
            )),
            then_: Box::new(lit_int(1)),
            else_: Box::new(lit_int(0)),
        };
        assert!(matches!(
            closed_value(&mut env, failing).expect_err("div").kind,
            ErrorKind::Arithmetic
        ));
        assert!(matches!(
            closed_value(
                &mut env,
                ScalarExpr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(lit_int(i64::MIN)),
                },
            )
            .expect_err("neg")
            .kind,
            ErrorKind::Arithmetic
        ));
        env.insert_rel("T", rel_ints(&["a"], &[vec![1]]))
            .expect("T");
        let boom = rel("T")
            .extend("x", div(lit_int(1), lit_int(0)))
            .join(dum())
            .finish()
            .expect("join");
        assert!(matches!(
            interpret(&mut env, &boom).expect_err("left").kind,
            ErrorKind::Arithmetic
        ));
        let other = dum()
            .join(rel("T").extend("x", div(lit_int(1), lit_int(0))))
            .finish()
            .expect("join");
        assert!(matches!(
            interpret(&mut env, &other).expect_err("right").kind,
            ErrorKind::Arithmetic
        ));
        env.insert_rel("E", rel_ints(&["a"], &[])).expect("E");
        let quiet = rel("E")
            .extend("x", div(lit_int(1), lit_int(0)))
            .finish()
            .expect("empty");
        let result = interpret(&mut env, &quiet).expect("no tuple, no division");
        assert!(result.is_empty());
        assert_eq!(result.heading().attrs()[1].name.as_str(), "x");
        assert_eq!(result.heading().attrs()[1].ty, builtin("Int"));
    }

    #[test]
    fn cast_concat_selector_and_parameters() {
        let mut env = Env::new();
        let dec = TypeRef::dec(18, 4).expect("dec");
        let value = closed_value(&mut env, cast(lit_int(199), dec)).expect("cast");
        assert_eq!(
            value,
            Value::Dec {
                minor: 1_990_000,
                precision: 18,
                scale: 4,
            }
        );
        let three = cast(lit_int(3), TypeRef::dec(2, 1).expect("dec"));
        let two = cast(lit_int(2), TypeRef::dec(2, 1).expect("dec"));
        let err =
            closed_value(&mut env, cast(div(three, two), builtin("Int"))).expect_err("fraction");
        assert!(matches!(err.kind, ErrorKind::Arithmetic));
        let text = closed_value(&mut env, builder::concat(lit_text("Lon"), lit_text("don")))
            .expect("concat");
        assert_eq!(text, Value::Text("London".into()));
        define(
            &mut env,
            type_def(
                "Sno",
                builtin("Text"),
                Some(BoolExpr::Cmp(
                    attr("value").expect("value"),
                    CmpOp::Ne,
                    lit_text(""),
                )),
            )
            .expect("sno"),
        );
        let sno = closed_value(
            &mut env,
            ScalarExpr::Selector {
                ty: ident("Sno"),
                arg: Box::new(lit_text("S1")),
            },
        )
        .expect("selector");
        let the = closed_value(
            &mut env,
            ScalarExpr::The(Box::new(ScalarExpr::Selector {
                ty: ident("Sno"),
                arg: Box::new(lit_text("S1")),
            })),
        )
        .expect("the");
        assert_eq!(the, Value::Text("S1".into()));
        assert!(matches!(sno, Value::Nominal { .. }));
        let err = closed_value(
            &mut env,
            ScalarExpr::Selector {
                ty: ident("Sno"),
                arg: Box::new(lit_text("")),
            },
        )
        .expect_err("constraint");
        assert!(matches!(
            err.kind,
            ErrorKind::Constraint {
                kind: ConstraintKind::Type,
                ..
            }
        ));
        env.insert_rel("S", rel_ints(&["status"], &[vec![20], vec![10]]))
            .expect("S");
        env.set_params(vec![Value::Int(20)]);
        let query = rel("S")
            .restrict(BoolExpr::Cmp(
                attr("status").expect("status"),
                CmpOp::Ge,
                param(1).expect("param"),
            ))
            .finish()
            .expect("query");
        assert_eq!(
            interpret(&mut env, &query).expect("eval"),
            rel_ints(&["status"], &[vec![20]])
        );
    }

    #[test]
    fn sums_match_construct_and_fall_through() {
        let mut env = Env::new();
        define(
            &mut env,
            union_type(
                "Shape",
                &[],
                &[
                    VariantDef {
                        name: ident("Circle"),
                        fields: vec![(ident("radius"), builtin("Int"))],
                    },
                    VariantDef {
                        name: ident("Rect"),
                        fields: vec![(ident("w"), builtin("Int")), (ident("h"), builtin("Int"))],
                    },
                    VariantDef {
                        name: ident("Point"),
                        fields: Vec::new(),
                    },
                ],
                None,
            )
            .expect("shape"),
        );
        let circle =
            construct(builtin("Shape"), "Circle", &[("radius", lit_int(3))]).expect("circle");
        let rect = construct(
            builtin("Shape"),
            "Rect",
            &[("w", lit_int(1)), ("h", lit_int(1))],
        )
        .expect("rect");
        let point = construct(builtin("Shape"), "Point", &[]).expect("point");
        let order = dee()
            .extend_all(&[("c", circle.clone()), ("r", rect), ("p", point.clone())])
            .extend(
                "n",
                ScalarExpr::If {
                    cond: Box::new(BoolExpr::And(
                        Box::new(BoolExpr::Cmp(
                            attr("c").expect("c"),
                            CmpOp::Lt,
                            attr("r").expect("r"),
                        )),
                        Box::new(BoolExpr::Cmp(
                            attr("r").expect("r"),
                            CmpOp::Lt,
                            attr("p").expect("p"),
                        )),
                    )),
                    then_: Box::new(lit_int(1)),
                    else_: Box::new(lit_int(0)),
                },
            )
            .finish()
            .expect("order");
        assert_eq!(
            cell(&interpret(&mut env, &order).expect("eval"), "n"),
            Value::Int(1)
        );
        let classified = dee()
            .extend("shape", circle)
            .extend(
                "n",
                case_expr(
                    attr("shape").expect("shape"),
                    vec![
                        CaseArm {
                            pattern: Pattern::Variant {
                                ty: ident("Shape"),
                                args: Vec::new(),
                                variant: ident("Circle"),
                                fields: vec![FieldPat {
                                    field: ident("radius"),
                                    pat: Some(Box::new(Pattern::Bind(ident("r")))),
                                }],
                            },
                            guard: None,
                            body: CaseBody::Scalar(Box::new(attr("r").expect("r"))),
                        },
                        CaseArm {
                            pattern: Pattern::Variant {
                                ty: ident("Shape"),
                                args: Vec::new(),
                                variant: ident("Point"),
                                fields: Vec::new(),
                            },
                            guard: None,
                            body: CaseBody::Scalar(Box::new(lit_int(0))),
                        },
                        CaseArm {
                            pattern: Pattern::Wild,
                            guard: None,
                            body: CaseBody::Scalar(Box::new(lit_int(-1))),
                        },
                    ],
                ),
            )
            .finish()
            .expect("case");
        assert_eq!(
            cell(&interpret(&mut env, &classified).expect("eval"), "n"),
            Value::Int(3)
        );
        let is_point = dee()
            .extend("shape", point.clone())
            .extend(
                "n",
                ScalarExpr::If {
                    cond: Box::new(
                        is_variant(attr("shape").expect("shape"), builtin("Shape"), "Point")
                            .expect("is"),
                    ),
                    then_: Box::new(lit_int(1)),
                    else_: Box::new(lit_int(0)),
                },
            )
            .finish()
            .expect("is");
        assert_eq!(
            cell(&interpret(&mut env, &is_point).expect("eval"), "n"),
            Value::Int(1)
        );
        let open = dee()
            .extend("shape", point)
            .extend(
                "n",
                case_expr(
                    attr("shape").expect("shape"),
                    vec![CaseArm {
                        pattern: Pattern::Variant {
                            ty: ident("Shape"),
                            args: Vec::new(),
                            variant: ident("Circle"),
                            fields: vec![FieldPat {
                                field: ident("radius"),
                                pat: Some(Box::new(Pattern::Wild)),
                            }],
                        },
                        guard: None,
                        body: CaseBody::Scalar(Box::new(lit_int(1))),
                    }],
                ),
            )
            .finish()
            .expect("open");
        let err = interpret(&mut env, &open).expect_err("fallthrough");
        assert!(matches!(err.kind, ErrorKind::Type));
        let safe = dee()
            .extend(
                "shape",
                construct(builtin("Shape"), "Point", &[]).expect("point"),
            )
            .extend(
                "n",
                case_expr(
                    attr("shape").expect("shape"),
                    vec![
                        CaseArm {
                            pattern: Pattern::Variant {
                                ty: ident("Shape"),
                                args: Vec::new(),
                                variant: ident("Point"),
                                fields: Vec::new(),
                            },
                            guard: None,
                            body: CaseBody::Scalar(Box::new(lit_int(1))),
                        },
                        CaseArm {
                            pattern: Pattern::Variant {
                                ty: ident("Shape"),
                                args: Vec::new(),
                                variant: ident("Circle"),
                                fields: vec![FieldPat {
                                    field: ident("radius"),
                                    pat: Some(Box::new(Pattern::Bind(ident("r")))),
                                }],
                            },
                            guard: None,
                            body: CaseBody::Scalar(Box::new(div(
                                attr("r").expect("r"),
                                lit_int(0),
                            ))),
                        },
                        CaseArm {
                            pattern: Pattern::Wild,
                            guard: None,
                            body: CaseBody::Scalar(Box::new(lit_int(0))),
                        },
                    ],
                ),
            )
            .finish()
            .expect("safe");
        assert_eq!(
            cell(&interpret(&mut env, &safe).expect("eval"), "n"),
            Value::Int(1)
        );
    }

    #[test]
    fn option_instantiations_are_distinct_nominal_types() {
        let mut env = Env::new();
        let none = construct(
            type_app("Option", &[builtin("Int")]).expect("app"),
            "None",
            &[],
        )
        .expect("none");
        let some = construct(
            type_app("Option", &[builtin("Int")]).expect("app"),
            "Some",
            &[("value", lit_int(1))],
        )
        .expect("some");
        let order = dee()
            .extend_all(&[("n", none), ("s", some)])
            .extend(
                "k",
                ScalarExpr::If {
                    cond: Box::new(BoolExpr::Cmp(
                        attr("n").expect("n"),
                        CmpOp::Lt,
                        attr("s").expect("s"),
                    )),
                    then_: Box::new(lit_int(1)),
                    else_: Box::new(lit_int(0)),
                },
            )
            .finish()
            .expect("order");
        assert_eq!(
            cell(&interpret(&mut env, &order).expect("eval"), "k"),
            Value::Int(1)
        );
        let mixed = dee()
            .extend_all(&[
                (
                    "a",
                    construct(
                        type_app("Option", &[builtin("Int")]).expect("int"),
                        "None",
                        &[],
                    )
                    .expect("a"),
                ),
                (
                    "b",
                    construct(
                        type_app("Option", &[builtin("Text")]).expect("text"),
                        "None",
                        &[],
                    )
                    .expect("b"),
                ),
            ])
            .extend(
                "k",
                ScalarExpr::If {
                    cond: Box::new(BoolExpr::Cmp(
                        attr("a").expect("a"),
                        CmpOp::Eq,
                        attr("b").expect("b"),
                    )),
                    then_: Box::new(lit_int(1)),
                    else_: Box::new(lit_int(0)),
                },
            )
            .finish()
            .expect("mixed");
        assert!(matches!(
            interpret(&mut env, &mixed).expect_err("types").kind,
            ErrorKind::Type
        ));
        let bare = construct(builtin("Option"), "None", &[]).expect("bare");
        assert!(matches!(
            closed_value(&mut env, bare).expect_err("template").kind,
            ErrorKind::Type
        ));
    }

    #[test]
    fn nesting_past_four_constructors_is_rejected() {
        let mut env = Env::new();
        define(
            &mut env,
            union_type(
                "Expr",
                &[],
                &[
                    VariantDef {
                        name: ident("Lit"),
                        fields: vec![(ident("n"), builtin("Int"))],
                    },
                    VariantDef {
                        name: ident("Add"),
                        fields: vec![
                            (ident("left"), builtin("Expr")),
                            (ident("right"), builtin("Expr")),
                        ],
                    },
                ],
                None,
            )
            .expect("expr"),
        );
        let mut expr = construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit");
        for _ in 0..3 {
            expr = construct(
                builtin("Expr"),
                "Add",
                &[
                    ("left", expr),
                    (
                        "right",
                        construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit"),
                    ),
                ],
            )
            .expect("add");
        }
        closed_value(&mut env, expr).expect("depth 4");
        let mut expr = construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit");
        for _ in 0..4 {
            expr = construct(
                builtin("Expr"),
                "Add",
                &[
                    ("left", expr),
                    (
                        "right",
                        construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit"),
                    ),
                ],
            )
            .expect("add");
        }
        let err = closed_value(&mut env, expr).expect_err("depth 5");
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::Depth)));
    }

    fn count(name: &str) -> AggItem {
        AggItem {
            name: ident(name),
            func: AggFunc::Count,
            arg: None,
        }
    }

    fn agg(name: &str, func: AggFunc, arg: ScalarExpr) -> AggItem {
        AggItem {
            name: ident(name),
            func,
            arg: Some(arg),
        }
    }

    fn lit_bool(value: bool) -> ScalarExpr {
        ScalarExpr::Lit(crate::ast::Literal::Bool(value))
    }

    fn names(relation: &RelationValue) -> Vec<&str> {
        relation
            .heading()
            .attrs()
            .iter()
            .map(|attr| attr.name.as_str())
            .collect()
    }

    #[test]
    fn summarize_groups_and_the_empty_grand_aggregate() {
        let mut env = Env::new();
        let rows = rel_ints(&["a", "b"], &[vec![1, 10], vec![1, 20], vec![2, 5]]);
        env.insert_rel("S", rows).expect("S");
        let grouped = rel("S")
            .summarize(
                &["a"],
                vec![
                    count("n"),
                    agg("total", AggFunc::Sum, attr("b").expect("b")),
                ],
            )
            .finish()
            .expect("summarize");
        let result = interpret(&mut env, &grouped).expect("eval");
        assert_eq!(names(&result), ["a", "n", "total"]);
        assert_eq!(
            result,
            rel_ints(&["a", "n", "total"], &[vec![1, 2, 30], vec![2, 1, 5]])
        );
        let ordered = rel("S")
            .summarize(&["b", "a"], vec![count("n")])
            .finish()
            .expect("order");
        assert_eq!(
            names(&interpret(&mut env, &ordered).expect("order")),
            ["b", "a", "n"]
        );
        let grand = rel("S")
            .summarize(
                &[],
                vec![
                    count("n"),
                    agg("lo", AggFunc::Min, attr("b").expect("b")),
                    agg("hi", AggFunc::Max, attr("b").expect("b")),
                    agg("total", AggFunc::Sum, attr("b").expect("b")),
                ],
            )
            .finish()
            .expect("grand");
        let result = interpret(&mut env, &grand).expect("grand");
        assert_eq!(cell(&result, "n"), Value::Int(3));
        assert_eq!(cell(&result, "lo"), Value::Int(5));
        assert_eq!(cell(&result, "hi"), Value::Int(20));
        assert_eq!(cell(&result, "total"), Value::Int(35));
        env.insert_rel("E", rel_ints(&["a", "b"], &[])).expect("E");
        let empty_by = rel("E")
            .summarize(
                &["a"],
                vec![agg("x", AggFunc::Sum, div(lit_int(1), lit_int(0)))],
            )
            .finish()
            .expect("empty by");
        let result = interpret(&mut env, &empty_by).expect("no group, no division");
        assert!(result.is_empty());
        assert_eq!(names(&result), ["a", "x"]);
        let grand_count = rel("E")
            .summarize(&[], vec![count("n")])
            .finish()
            .expect("count");
        assert_eq!(
            cell(&interpret(&mut env, &grand_count).expect("zero"), "n"),
            Value::Int(0)
        );
        for func in [
            AggFunc::Sum,
            AggFunc::Min,
            AggFunc::Max,
            AggFunc::And,
            AggFunc::Or,
        ] {
            let arg = if func == AggFunc::And || func == AggFunc::Or {
                lit_bool(true)
            } else {
                attr("b").expect("b")
            };
            let query = rel("E")
                .summarize(&[], vec![agg("x", func, arg)])
                .finish()
                .expect("empty");
            assert!(matches!(
                interpret(&mut env, &query).expect_err("empty").kind,
                ErrorKind::Arithmetic
            ));
        }
        let bad = rel("S")
            .summarize(
                &[],
                vec![agg("x", AggFunc::Sum, attr("missing").expect("missing"))],
            )
            .finish()
            .expect("missing");
        assert!(matches!(
            interpret(&mut env, &bad).expect_err("name").kind,
            ErrorKind::Type
        ));
        let counted = rel("S")
            .summarize(
                &[],
                vec![AggItem {
                    name: ident("n"),
                    func: AggFunc::Count,
                    arg: Some(lit_int(1)),
                }],
            )
            .finish()
            .expect("count arg");
        assert!(matches!(
            interpret(&mut env, &counted).expect_err("count").kind,
            ErrorKind::Type
        ));
        let duplicate = rel("S")
            .summarize(&["a"], vec![count("a")])
            .finish()
            .expect("dup");
        assert!(matches!(
            interpret(&mut env, &duplicate).expect_err("dup").kind,
            ErrorKind::Type
        ));
        env.insert_rel("K", rel_ints(&["k"], &[vec![1], vec![2]]))
            .expect("K");
        let exploding = ScalarExpr::If {
            cond: Box::new(BoolExpr::Cmp(attr("k").expect("k"), CmpOp::Eq, lit_int(1))),
            then_: Box::new(lit_bool(false)),
            else_: Box::new(ScalarExpr::If {
                cond: Box::new(BoolExpr::Cmp(
                    div(lit_int(1), lit_int(0)),
                    CmpOp::Eq,
                    lit_int(1),
                )),
                then_: Box::new(lit_bool(true)),
                else_: Box::new(lit_bool(false)),
            }),
        };
        let query = rel("K")
            .summarize(&[], vec![agg("x", AggFunc::And, exploding)])
            .finish()
            .expect("and");
        assert!(matches!(
            interpret(&mut env, &query).expect_err("later tuple").kind,
            ErrorKind::Arithmetic
        ));
    }

    #[test]
    fn group_ungroup_wrap_and_unwrap() {
        let mut env = Env::new();
        let rows = rel_ints(
            &["a", "b", "c"],
            &[vec![1, 10, 7], vec![1, 20, 8], vec![2, 30, 9]],
        );
        env.insert_rel("R", rows.clone()).expect("R");
        let grouped = rel("R").group(&["c", "b"], "g").finish().expect("group");
        let result = interpret(&mut env, &grouped).expect("group");
        assert_eq!(names(&result), ["a", "g"]);
        let g1 = rel_ints(&["c", "b"], &[vec![7, 10], vec![8, 20]]);
        let g2 = rel_ints(&["c", "b"], &[vec![9, 30]]);
        let heading = Heading::try_new(vec![
            (ident("a"), builtin("Int")),
            (ident("g"), TypeRef::Relation(g1.heading().clone())),
        ])
        .expect("heading");
        let expected = RelationValue::try_new(
            heading,
            [
                Tuple::new(vec![Value::Int(1), Value::Relation(g1)]),
                Tuple::new(vec![Value::Int(2), Value::Relation(g2)]),
            ],
        )
        .expect("expected");
        assert_eq!(result, expected);
        let round = rel("R")
            .group(&["c", "b"], "g")
            .ungroup("g")
            .finish()
            .expect("ungroup");
        let result = interpret(&mut env, &round).expect("ungroup");
        assert_eq!(names(&result), ["a", "c", "b"]);
        assert_eq!(result, rows);
        let wrapped = rel("R").wrap(&["c", "b"], "t").finish().expect("wrap");
        let result = interpret(&mut env, &wrapped).expect("wrap");
        assert_eq!(names(&result), ["a", "t"]);
        let unwrapped = rel("R")
            .wrap(&["c", "b"], "t")
            .unwrap("t")
            .finish()
            .expect("unwrap");
        let result = interpret(&mut env, &unwrapped).expect("unwrap");
        assert_eq!(names(&result), ["a", "c", "b"]);
        assert_eq!(result, rows);
        env.insert_rel("E", rel_ints(&["a", "b"], &[])).expect("E");
        let all = rel("E").group(&["a", "b"], "g").finish().expect("all");
        let result = interpret(&mut env, &all).expect("all");
        assert_eq!(result.len(), 1);
        assert_eq!(names(&result), ["g"]);
        assert_eq!(
            cell(&result, "g"),
            Value::Relation(rel_ints(&["a", "b"], &[]))
        );
        let none = rel("E").group(&["a"], "g").finish().expect("none");
        let result = interpret(&mut env, &none).expect("none");
        assert!(result.is_empty());
        assert_eq!(names(&result), ["b", "g"]);
        let wrapped_empty = rel("E")
            .wrap(&["a", "b"], "t")
            .finish()
            .expect("wrap empty");
        let result = interpret(&mut env, &wrapped_empty).expect("wrap empty");
        assert!(result.is_empty());
        assert_eq!(names(&result), ["t"]);
        let full = rel("R")
            .group(&["a", "b", "c"], "g")
            .finish()
            .expect("full");
        let result = interpret(&mut env, &full).expect("full");
        assert_eq!(result.len(), 1);
        assert_eq!(cell(&result, "g"), Value::Relation(rows));
        let nested = Heading::try_new(vec![(ident("a"), builtin("Int"))]).expect("nested");
        let heading = Heading::try_new(vec![
            (ident("k"), builtin("Int")),
            (ident("parts"), TypeRef::Relation(nested.clone())),
        ])
        .expect("heading");
        let empty = RelationValue::try_new(nested.clone(), []).expect("empty");
        let some =
            RelationValue::try_new(nested, [Tuple::new(vec![Value::Int(10)])]).expect("some");
        env.insert_rel(
            "P",
            RelationValue::try_new(
                heading,
                [
                    Tuple::new(vec![Value::Int(1), Value::Relation(empty)]),
                    Tuple::new(vec![Value::Int(2), Value::Relation(some)]),
                ],
            )
            .expect("P"),
        )
        .expect("insert");
        let flat = rel("P").ungroup("parts").finish().expect("flat");
        let result = interpret(&mut env, &flat).expect("flat");
        assert_eq!(names(&result), ["k", "a"]);
        assert_eq!(result, rel_ints(&["k", "a"], &[vec![2, 10]]));
        let info = Heading::try_new(vec![(ident("city"), builtin("Text"))]).expect("info");
        let heading = Heading::try_new(vec![
            (ident("info"), TypeRef::Tuple(info)),
            (ident("city"), builtin("Text")),
        ])
        .expect("heading");
        env.insert_rel(
            "C",
            RelationValue::try_new(
                heading,
                [Tuple::new(vec![
                    Value::Tuple(Tuple::new(vec![Value::Text("London".into())])),
                    Value::Text("Paris".into()),
                ])],
            )
            .expect("C"),
        )
        .expect("insert");
        let err = interpret(&mut env, &rel("C").unwrap("info").finish().expect("unwrap"))
            .expect_err("collide");
        assert!(matches!(err.kind, ErrorKind::Type));
        let err = interpret(
            &mut env,
            &rel("R").group(&["a"], "b").finish().expect("collide"),
        )
        .expect_err("name");
        assert!(matches!(err.kind, ErrorKind::Type));
    }

    #[test]
    fn group_counts_the_relation_toward_nesting_depth() {
        let mut env = Env::new();
        define(
            &mut env,
            union_type(
                "Expr",
                &[],
                &[
                    VariantDef {
                        name: ident("Lit"),
                        fields: vec![(ident("n"), builtin("Int"))],
                    },
                    VariantDef {
                        name: ident("Add"),
                        fields: vec![
                            (ident("left"), builtin("Expr")),
                            (ident("right"), builtin("Expr")),
                        ],
                    },
                ],
                None,
            )
            .expect("expr"),
        );
        let nest = |levels: usize| {
            let mut expr = construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit");
            for _ in 0..levels {
                expr = construct(
                    builtin("Expr"),
                    "Add",
                    &[
                        ("left", expr),
                        (
                            "right",
                            construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit"),
                        ),
                    ],
                )
                .expect("add");
            }
            expr
        };
        let legal = dee()
            .extend("v", nest(2))
            .group(&["v"], "g")
            .finish()
            .expect("group");
        interpret(&mut env, &legal).expect("relation depth 4");
        let deep = nest(3);
        let grouped = dee()
            .extend("v", deep.clone())
            .group(&["v"], "g")
            .finish()
            .expect("group");
        assert!(matches!(
            interpret(&mut env, &grouped).expect_err("depth").kind,
            ErrorKind::Limits(LimitKind::Depth)
        ));
        let wrapped = dee()
            .extend("v", deep)
            .wrap(&["v"], "t")
            .finish()
            .expect("wrap");
        assert!(matches!(
            interpret(&mut env, &wrapped).expect_err("depth").kind,
            ErrorKind::Limits(LimitKind::Depth)
        ));
    }

    #[test]
    fn relation_comparison_and_tuple_patterns() {
        let mut env = Env::new();
        env.insert_rel("S", rel_ints(&["a"], &[vec![1], vec![2]]))
            .expect("S");
        env.insert_rel("T", rel_ints(&["a"], &[vec![1]]))
            .expect("T");
        let pred = BoolExpr::RelCmp(
            Box::new(RelExpr::Var(ident("T"))),
            RelCmpOp::Subset,
            Box::new(RelExpr::Var(ident("S"))),
        );
        let query = rel("S")
            .restrict(pred)
            .project(["a"])
            .finish()
            .expect("query");
        assert_eq!(interpret(&mut env, &query).expect("eval").len(), 2);
        let inner = Heading::try_new(vec![
            (ident("city"), builtin("Text")),
            (ident("status"), builtin("Int")),
        ])
        .expect("inner");
        let heading =
            Heading::try_new(vec![(ident("info"), TypeRef::Tuple(inner))]).expect("heading");
        let tuple = Tuple::new(vec![Value::Tuple(Tuple::new(vec![
            Value::Text("London".into()),
            Value::Int(20),
        ]))]);
        env.insert_rel("R", RelationValue::try_new(heading, [tuple]).expect("R"))
            .expect("insert");
        let query = rel("R")
            .extend(
                "city",
                case_expr(
                    attr("info").expect("info"),
                    vec![CaseArm {
                        pattern: Pattern::Tuple(vec![
                            FieldPat {
                                field: ident("city"),
                                pat: Some(Box::new(Pattern::Bind(ident("c")))),
                            },
                            FieldPat {
                                field: ident("status"),
                                pat: Some(Box::new(Pattern::Wild)),
                            },
                        ]),
                        guard: None,
                        body: CaseBody::Scalar(Box::new(attr("c").expect("c"))),
                    }],
                ),
            )
            .finish()
            .expect("case");
        assert_eq!(
            cell(&interpret(&mut env, &query).expect("eval"), "city"),
            Value::Text("London".into())
        );
    }

    #[test]
    fn metamorphic_identities_hold_for_fixed_seeds() {
        for seed in [1_u64, 7] {
            let mut rng = Rng(seed);
            for _ in 0..8 {
                let mut env = Env::new();
                let left = gen_rel(&mut rng);
                let middle = gen_rel(&mut rng);
                let right = gen_rel(&mut rng);
                env.insert_rel("r", left.clone()).expect("r");
                env.insert_rel("s", middle).expect("s");
                env.insert_rel("t", right).expect("t");
                let union = interpret(&mut env, &rel("r").union(rel("r")).finish().expect("u"))
                    .expect("union");
                assert_eq!(union, left);
                let cleared = interpret(&mut env, &rel("r").minus(rel("r")).finish().expect("m"))
                    .expect("minus");
                assert!(cleared.is_empty());
                assert_eq!(cleared.heading(), left.heading());
                assert_eq!(
                    interpret(&mut env, &rel("r").join(dee()).finish().expect("dee")).expect("dee"),
                    left
                );
                assert_eq!(
                    interpret(&mut env, &rel("r").join(rel("s")).finish().expect("js"))
                        .expect("js"),
                    interpret(&mut env, &rel("s").join(rel("r")).finish().expect("sj"))
                        .expect("sj")
                );
                assert_eq!(
                    interpret(
                        &mut env,
                        &rel("r")
                            .join(rel("s"))
                            .join(rel("t"))
                            .finish()
                            .expect("left")
                    )
                    .expect("assoc"),
                    interpret(
                        &mut env,
                        &rel("r")
                            .join(rel("s").join(rel("t")))
                            .finish()
                            .expect("right")
                    )
                    .expect("assoc")
                );
                let name = left.heading().attrs()[0].name.as_str();
                let once = interpret(&mut env, &rel("r").project([name]).finish().expect("p"))
                    .expect("once");
                let twice = interpret(
                    &mut env,
                    &rel("r")
                        .project([name])
                        .project([name])
                        .finish()
                        .expect("pp"),
                )
                .expect("twice");
                assert_eq!(once, twice);
                let parts = rel("r")
                    .matching(rel("s"))
                    .union(rel("r").not_matching(rel("s")))
                    .finish()
                    .expect("parts");
                assert_eq!(interpret(&mut env, &parts).expect("parts"), left);
                if left.heading().get(&ident("a")).is_some() {
                    let both = rel("r")
                        .restrict(BoolExpr::And(
                            Box::new(attr("a").expect("a").ge(lit_int(1))),
                            Box::new(BoolExpr::Cmp(attr("a").expect("a"), CmpOp::Le, lit_int(2))),
                        ))
                        .finish()
                        .expect("both");
                    let split = rel("r")
                        .restrict(attr("a").expect("a").ge(lit_int(1)))
                        .restrict(BoolExpr::Cmp(attr("a").expect("a"), CmpOp::Le, lit_int(2)))
                        .finish()
                        .expect("split");
                    assert_eq!(
                        interpret(&mut env, &both).expect("both"),
                        interpret(&mut env, &split).expect("split")
                    );
                }
            }
        }
    }

    fn statement_writes(stmt: Statement) -> Vec<Write> {
        let Statement::Writes(writes) = stmt else {
            panic!("writes");
        };
        writes
    }

    fn run(env: &mut Env, stmt: Statement) -> Result<RelationValue> {
        interpret_writes(env, &statement_writes(stmt))
    }

    #[test]
    fn assignment_of_union_and_minus_uses_the_snapshot() {
        let mut env = Env::new();
        let s = rel_ints(&["sno", "city"], &[vec![1, 10], vec![2, 20]]);
        let t = rel_ints(&["sno", "city"], &[vec![2, 20]]);
        env.insert_rel("S", s.clone()).expect("S");
        env.insert_rel("T", t).expect("T");

        let unioned = run(
            &mut env,
            builder::assign("S", rel("S").union(rel("S")).finish().expect("union"))
                .expect("assign"),
        )
        .expect("union");
        assert_eq!(unioned, s);
        assert_eq!(env.rels[&ident("S")], s);

        let cleared = run(
            &mut env,
            builder::assign("S", rel("S").minus(rel("S")).finish().expect("minus"))
                .expect("assign"),
        )
        .expect("minus");
        assert!(cleared.is_empty());
        assert_eq!(cleared.heading(), s.heading());
        assert_eq!(env.rels[&ident("S")], cleared);

        env.insert_rel("S", s.clone()).expect_err("still present");
        env.rels.insert(ident("S"), s.clone());
        let different = relation(vec![
            TupleBuilder::new()
                .field("sno", lit_int(1))
                .field("city", lit_int(99)),
        ]);
        let kept = run(
            &mut env,
            builder::assign("S", rel("S").minus(different).finish().expect("minus"))
                .expect("assign"),
        )
        .expect("payload");
        assert_eq!(kept, s);

        env.rels.insert(ident("S"), s.clone());
        let arms = vec![
            Write::Assign {
                target: ident("S"),
                expr: rel("S").minus(rel("S")).finish().expect("minus"),
            },
            Write::Assign {
                target: ident("T"),
                expr: rel("S").finish().expect("s"),
            },
        ];
        let both = interpret_writes(&mut env, &arms).expect("both");
        assert!(both.is_empty());
        assert!(both.heading().is_empty());
        assert!(env.rels[&ident("S")].is_empty());
        assert_eq!(env.rels[&ident("S")].heading(), s.heading());
        assert_eq!(env.rels[&ident("T")], s);
    }

    #[test]
    fn insert_delete_and_update_keep_the_old_relation_on_a_key_error() {
        let mut env = Env::new();
        let s = rel_ints(&["sno", "city"], &[vec![1, 10]]);
        let t = rel_ints(&["sno", "city"], &[vec![2, 20]]);
        env.insert_rel("S", s.clone()).expect("S");
        env.insert_rel("T", t.clone()).expect("T");

        let added = relation(vec![
            TupleBuilder::new()
                .field("sno", lit_int(2))
                .field("city", lit_int(20)),
        ]);
        let inserted = run(
            &mut env,
            builder::insert("S", added.finish().expect("row")).expect("insert"),
        )
        .expect("insert");
        assert_eq!(
            inserted,
            rel_ints(&["sno", "city"], &[vec![1, 10], vec![2, 20]])
        );

        let duplicate = relation(vec![
            TupleBuilder::new()
                .field("sno", lit_int(1))
                .field("city", lit_int(10)),
        ]);
        let err = run(
            &mut env,
            builder::insert("S", duplicate.finish().expect("row")).expect("insert"),
        )
        .expect_err("duplicate");
        assert!(matches!(
            err.kind,
            ErrorKind::Constraint {
                kind: ConstraintKind::Key,
                ..
            }
        ));
        assert_eq!(
            env.rels[&ident("S")],
            rel_ints(&["sno", "city"], &[vec![1, 10], vec![2, 20]])
        );

        let before_s = env.rels[&ident("S")].clone();
        let arms = vec![
            Write::Assign {
                target: ident("T"),
                expr: rel("S").minus(rel("S")).finish().expect("minus"),
            },
            Write::Insert {
                target: ident("S"),
                expr: relation(vec![
                    TupleBuilder::new()
                        .field("sno", lit_int(1))
                        .field("city", lit_int(10)),
                ])
                .finish()
                .expect("row"),
            },
        ];
        let err = interpret_writes(&mut env, &arms).expect_err("atomic");
        assert!(matches!(
            err.kind,
            ErrorKind::Constraint {
                kind: ConstraintKind::Key,
                ..
            }
        ));
        assert_eq!(env.rels[&ident("S")], before_s);
        assert_eq!(env.rels[&ident("T")], t);

        let deleted = run(&mut env, builder::delete("S", None).expect("delete")).expect("delete");
        assert!(deleted.is_empty());
        assert_eq!(deleted.heading(), s.heading());
        assert_eq!(env.rels[&ident("S")], deleted);

        env.rels.insert(ident("S"), s.clone());
        let updated = run(
            &mut env,
            builder::update("S", None, &[("city", lit_int(0))]).expect("update"),
        )
        .expect("update");
        assert_eq!(updated, rel_ints(&["sno", "city"], &[vec![1, 0]]));

        env.rels.insert(ident("S"), s.clone());
        let swapped = run(
            &mut env,
            builder::update(
                "S",
                None,
                &[
                    ("sno", attr("city").expect("city")),
                    ("city", attr("sno").expect("sno")),
                ],
            )
            .expect("swap"),
        )
        .expect("swap");
        assert_eq!(swapped, rel_ints(&["sno", "city"], &[vec![10, 1]]));

        env.rels.insert(ident("S"), s.clone());
        let err = run(
            &mut env,
            builder::update("S", None, &[("city", div(lit_int(1), lit_int(0)))]).expect("div"),
        )
        .expect_err("div");
        assert!(matches!(err.kind, ErrorKind::Arithmetic));
        assert_eq!(env.rels[&ident("S")], s);

        let reversed = relation(vec![
            TupleBuilder::new()
                .field("city", lit_int(99))
                .field("sno", lit_int(7)),
        ]);
        let replaced = run(
            &mut env,
            builder::assign("S", reversed.finish().expect("lit")).expect("assign"),
        )
        .expect("align");
        let tuple = replaced.iter().next().expect("row");
        assert_eq!(replaced.heading().attrs()[0].name, ident("sno"));
        assert_eq!(tuple.values()[0], Value::Int(7));
        assert_eq!(tuple.values()[1], Value::Int(99));
    }

    fn bound_plan(env: &mut Env, expr: &RelExpr) -> Result<Op> {
        let (rels, _) = catalog(env)?;
        let params = param_types(env)?;
        let mut snap = CatalogSnapshot {
            rels,
            types: env.types.clone(),
            params,
            operators: std::collections::BTreeMap::new(),
        };
        let bound = bind_query(&mut snap, expr)?;
        env.types = snap.types;
        lower(&bound)
    }

    fn same_outcome(left: Result<RelationValue>, right: Result<RelationValue>) {
        match (left, right) {
            (Ok(left), Ok(right)) => assert_eq!(left, right),
            (Err(left), Err(right)) => assert_eq!(left.kind, right.kind),
            (left, right) => panic!("rewrite changed the outcome: {left:?} vs {right:?}"),
        }
    }

    fn agrees(env: &mut Env, built: crate::builder::RelBuilder) {
        let expr = built.finish().expect("query");
        let direct = interpret(env, &expr);
        let plan = bound_plan(env, &expr).expect("plan");
        let lowered = interpret_op(env, &plan);
        same_outcome(direct, lowered);
        let rewritten = crate::logical::rewrite(&plan).expect("rewrite");
        let via = interpret_op(env, &rewritten);
        let direct = interpret(env, &expr);
        same_outcome(direct, via);
    }

    fn scalar_has_div(expr: &BoundScalar) -> bool {
        match expr {
            BoundScalar::Binary(BinOp::Div, _, _) => true,
            BoundScalar::Binary(_, left, right) => scalar_has_div(left) || scalar_has_div(right),
            BoundScalar::Unary(_, arg) | BoundScalar::The(arg) | BoundScalar::Cast { arg, .. } => {
                scalar_has_div(arg)
            }
            BoundScalar::If(cond, then_arm, else_arm) => {
                bool_has_div(cond) || scalar_has_div(then_arm) || scalar_has_div(else_arm)
            }
            _ => false,
        }
    }

    fn bool_has_div(pred: &BoundBool) -> bool {
        match pred {
            BoundBool::Not(inner) => bool_has_div(inner),
            BoundBool::And(left, right) | BoundBool::Or(left, right) => {
                bool_has_div(left) || bool_has_div(right)
            }
            BoundBool::Cmp(left, _, right) => scalar_has_div(left) || scalar_has_div(right),
            _ => false,
        }
    }

    fn plan_has_div(op: &Op) -> bool {
        match &op.kind {
            OpKind::Extend { input, items } => {
                plan_has_div(input) || items.iter().any(scalar_has_div)
            }
            OpKind::Project { input, .. }
            | OpKind::Restrict { input, .. }
            | OpKind::Rename { input }
            | OpKind::Summarize { input, .. }
            | OpKind::Group { input, .. }
            | OpKind::TClose { input, .. }
            | OpKind::Ungroup { input, .. }
            | OpKind::Wrap { input, .. }
            | OpKind::Unwrap { input, .. } => plan_has_div(input),
            OpKind::Top {
                input, from, to, ..
            } => plan_has_div(input) || scalar_has_div(from) || scalar_has_div(to),
            OpKind::Join { left, right, .. }
            | OpKind::Times { left, right }
            | OpKind::Union(left, right)
            | OpKind::Minus(left, right)
            | OpKind::Intersect(left, right)
            | OpKind::Matching { left, right, .. }
            | OpKind::NotMatching { left, right, .. }
            | OpKind::Let {
                value: left,
                body: right,
            } => plan_has_div(left) || plan_has_div(right),
            _ => false,
        }
    }

    #[test]
    fn rewritten_plan_matches_the_interpreter() {
        let mut env = Env::new();
        env.insert_rel(
            "R",
            rel_ints(&["a", "b"], &[vec![1, 10], vec![2, 20], vec![2, 30]]),
        )
        .expect("R");
        env.insert_rel("T", rel_ints(&["a"], &[vec![1], vec![2]]))
            .expect("T");
        env.insert_rel("S", rel_ints(&["a", "c"], &[vec![2, 7], vec![4, 8]]))
            .expect("S");
        env.insert_rel("E", rel_ints(&["a", "b"], &[])).expect("E");

        let boom = rel("T")
            .extend("x", div(lit_int(1), lit_int(0)))
            .join(dum())
            .finish()
            .expect("boom");
        assert!(matches!(
            interpret(&mut env, &boom).expect_err("before").kind,
            ErrorKind::Arithmetic
        ));
        let plan = bound_plan(&mut env, &boom).expect("plan");
        let rewritten = crate::logical::rewrite(&plan).expect("rewrite");
        assert!(matches!(rewritten.kind, OpKind::Join { .. }));
        assert!(plan_has_div(&rewritten));
        assert!(matches!(
            interpret_op(&mut env, &rewritten).expect_err("after").kind,
            ErrorKind::Arithmetic
        ));

        agrees(&mut env, rel("R").union(rel("R")));
        agrees(&mut env, rel("R").minus(rel("R")));
        agrees(&mut env, rel("R").join(dee()));
        agrees(&mut env, rel("R").join(dum()));
        agrees(&mut env, rel("R").union(rel("R").minus(rel("R"))));
        agrees(&mut env, rel("R").extend("z", lit_int(1)).project(["a"]));
        agrees(&mut env, rel("R").join(rel("S")).project(["a"]));
        agrees(&mut env, rel("R").join(rel("S")).project(["b"]));
        agrees(
            &mut env,
            rel("R").restrict(attr("a").expect("a").eq(lit_int(2))),
        );
        agrees(&mut env, rel("R").rename("a", "z").rename("z", "a"));
        agrees(&mut env, rel("R").rename("b", "c").project(["a", "c"]));
        agrees(
            &mut env,
            rel("R").restrict(BoolExpr::And(
                Box::new(BoolExpr::Lit(false)),
                Box::new(BoolExpr::Cmp(
                    div(lit_int(1), lit_int(0)),
                    CmpOp::Eq,
                    lit_int(1),
                )),
            )),
        );
        agrees(
            &mut env,
            rel("R")
                .project(["a", "b"])
                .restrict(attr("a").expect("a").eq(lit_int(2))),
        );
        agrees(
            &mut env,
            rel("R").minus(rel("R").restrict(attr("a").expect("a").eq(lit_int(1)))),
        );
        agrees(
            &mut env,
            rel("T")
                .extend("x", div(lit_int(1), lit_int(0)))
                .project(["a"]),
        );
        agrees(
            &mut env,
            rel("E")
                .extend("x", div(lit_int(1), lit_int(0)))
                .project(["a"]),
        );
        agrees(&mut env, rel("R").intersect(rel("R")));
        agrees(&mut env, rel("R").times(dee()));
        agrees(&mut env, rel("R").times(dum()));
        agrees(&mut env, rel("R").matching(rel("S")));
        agrees(&mut env, rel("R").not_matching(rel("S")));
        agrees(
            &mut env,
            rel("R").join(rel("S")).restrict(BoolExpr::And(
                Box::new(attr("b").expect("b").eq(lit_int(20))),
                Box::new(attr("c").expect("c").eq(lit_int(7))),
            )),
        );
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }

    fn gen_rel(rng: &mut Rng) -> RelationValue {
        let mask = rng.below(7) + 1;
        let mut names = Vec::new();
        for (index, name) in ["a", "b", "c"].into_iter().enumerate() {
            if mask & (1 << index) != 0 {
                names.push(name);
            }
        }
        let mut rows = Vec::new();
        for _ in 0..rng.below(7) {
            rows.push((0..names.len()).map(|_| rng.below(4) as i64).collect());
        }
        rel_ints(&names, &rows)
    }
}
