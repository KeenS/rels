//! Physical plans. Operator choice is a fixed rule list, not a search.
//!
//! `MergeJoin` and `StreamAggregate` are selected only when the input order
//! already matches. Otherwise the plan hashes. `Sort` is not inserted to
//! manufacture that order. A `SORT BY "BTREE"` index can replace an unbounded
//! clustered scan when its tree order starts with the group or join key. `NestedLoop` is the plan for `TIMES` and for a
//! natural join with no shared attributes, at every cardinality. A pure
//! primary-key equality is `IndexLookup` with no `Filter`. `OR` and `NOT`
//! are not sargable. Executing a plan is [`ErrorKind::Unsupported`] until
//! the executor exists. [`explain`] builds the result relation in memory.
//!
//! [`ErrorKind::Unsupported`]: crate::error::ErrorKind::Unsupported

#![cfg_attr(not(test), allow(dead_code))]

mod cost;

use std::collections::{BTreeSet, HashMap};

use crate::ast::{AggFunc, CmpOp};
use crate::error::{Error, ErrorKind, Result};
use crate::logical::{AttrRef, BoundAgg, BoundBool, BoundScalar, Op, OpKind, RelId};
use crate::value::{Heading, Ident, RelationValue, Tuple, TypeRef, Value};

/// Order an operator produces. `Empty` matches every required key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Order {
    None,
    /// Major key first. Ordinals are this operator's heading.
    Keys(Vec<u16>),
    Empty,
}

/// One index the planner can probe. Attribute order is the index order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexStat {
    pub(crate) id: u32,
    pub(crate) attrs: Vec<u16>,
    pub(crate) unique: bool,
    pub(crate) clustered: bool,
    /// Key order kept so a parent can walk the tree.
    pub(crate) sort: bool,
    /// One cell per distinct key, with a stored count.
    pub(crate) distinct: bool,
    /// Distinct keys. Zero when `distinct` is false.
    pub(crate) groups: u64,
    pub(crate) height: u32,
    pub(crate) overflow: u64,
}

/// Cardinality and indexes of one stored relation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RelStat {
    pub(crate) cardinality: u64,
    pub(crate) indexes: Vec<IndexStat>,
}

/// Estimates and indexes. Missing relations are an internal error.
#[derive(Clone, Debug, Default)]
pub(crate) struct PhysCatalog {
    rels: HashMap<RelId, RelStat>,
}

impl PhysCatalog {
    pub(crate) fn new() -> Self {
        Self {
            rels: HashMap::new(),
        }
    }

    pub(crate) fn insert(&mut self, id: RelId, stat: RelStat) {
        self.rels.insert(id, stat);
    }

    fn get(&self, id: RelId) -> Result<&RelStat> {
        self.rels.get(&id).ok_or_else(|| internal("relation"))
    }
}

/// A physical operator. Headings use the same ordinals as the logical plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PhysOp {
    pub(crate) heading: Heading,
    pub(crate) order: Order,
    pub(crate) est_rows: u64,
    pub(crate) kind: PhysKind,
}

/// Operators the executor matches on. `Rename` is erased by rewriting ordinals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PhysKind {
    IndexScan {
        rel: RelId,
        index: u32,
        start: Vec<BoundScalar>,
        start_inclusive: bool,
        end: Vec<BoundScalar>,
        end_inclusive: bool,
        /// Accept this many in-bound records, then stop the leaf walk.
        stop: Option<BoundScalar>,
    },
    IndexLookup {
        rel: RelId,
        index: u32,
        key: Vec<BoundScalar>,
        /// `height + overflow`. Selection itself uses the prefix rule.
        cost: u64,
    },
    Filter {
        input: Box<PhysOp>,
        pred: BoundBool,
    },
    Project {
        input: Box<PhysOp>,
        keep: Vec<u16>,
        need_distinct: bool,
    },
    HashDistinct {
        input: Box<PhysOp>,
    },
    Extend {
        input: Box<PhysOp>,
        items: Vec<BoundScalar>,
    },
    HashJoin {
        build: Box<PhysOp>,
        probe: Box<PhysOp>,
        /// `(left ordinal, right ordinal)` in the original join, not build/probe order.
        on: Vec<(u16, u16)>,
        build_is_left: bool,
    },
    MergeJoin {
        left: Box<PhysOp>,
        right: Box<PhysOp>,
        on: Vec<(u16, u16)>,
    },
    IndexNestedLoop {
        outer: Box<PhysOp>,
        outer_is_left: bool,
        rel: RelId,
        index: u32,
        key: Vec<BoundScalar>,
        inner_attrs: Vec<u16>,
        lookup: bool,
    },
    NestedLoop {
        left: Box<PhysOp>,
        right: Box<PhysOp>,
    },
    HashSemi {
        outer: Box<PhysOp>,
        inner: Box<PhysOp>,
        on: Vec<(u16, u16)>,
    },
    HashAnti {
        outer: Box<PhysOp>,
        inner: Box<PhysOp>,
        on: Vec<(u16, u16)>,
    },
    IndexSemi {
        outer: Box<PhysOp>,
        rel: RelId,
        index: u32,
        key: Vec<BoundScalar>,
        inner_attrs: Vec<u16>,
        lookup: bool,
    },
    IndexAnti {
        outer: Box<PhysOp>,
        rel: RelId,
        index: u32,
        key: Vec<BoundScalar>,
        inner_attrs: Vec<u16>,
        lookup: bool,
    },
    HashUnion {
        left: Box<PhysOp>,
        right: Box<PhysOp>,
    },
    HashMinus {
        left: Box<PhysOp>,
        right: Box<PhysOp>,
    },
    HashIntersect {
        left: Box<PhysOp>,
        right: Box<PhysOp>,
    },
    /// Groups of a distinct index, in the projection's column order.
    DistinctScan {
        rel: RelId,
        index: u32,
        /// Index-attribute position for each output column.
        from: Vec<u16>,
    },
    /// Stored `COUNT()` groups. Every aggregate is `COUNT()`.
    DistinctCount {
        rel: RelId,
        index: u32,
        /// Index-attribute position for each group column.
        from: Vec<u16>,
        /// Number of `COUNT()` results, each the stored count.
        aggs: usize,
    },
    /// Probe a distinct index. Semi-join and the set operators share it.
    DistinctProbe {
        outer: Box<PhysOp>,
        rel: RelId,
        index: u32,
        /// Outer ordinals in index-attribute order.
        key: Vec<u16>,
        /// `true` keeps a present key. `false` keeps an absent key.
        emit_when_present: bool,
    },
    /// Union that scans the larger distinct index and remembers the other side.
    DistinctUnion {
        kept: Box<PhysOp>,
        rel: RelId,
        index: u32,
        /// Kept-tuple ordinals in index-attribute order.
        key: Vec<u16>,
        /// Index-attribute position for each output column.
        from: Vec<u16>,
    },
    HashAggregate {
        input: Box<PhysOp>,
        group: Vec<u16>,
        aggs: Vec<BoundAgg>,
    },
    StreamAggregate {
        input: Box<PhysOp>,
        group: Vec<u16>,
        aggs: Vec<BoundAgg>,
    },
    Sort {
        input: Box<PhysOp>,
        keys: Vec<u16>,
    },
    Materialize {
        input: Box<PhysOp>,
        body: Box<PhysOp>,
        slot: u16,
    },
    Group {
        input: Box<PhysOp>,
        cols: Vec<u16>,
    },
    /// Transitive closure of `input`. The heading is unchanged.
    TClose {
        input: Box<PhysOp>,
        from: u16,
        to: u16,
    },
    Ungroup {
        input: Box<PhysOp>,
        attr: u16,
    },
    Wrap {
        input: Box<PhysOp>,
        cols: Vec<u16>,
    },
    Unwrap {
        input: Box<PhysOp>,
        attr: u16,
    },
    /// Positions `from + 1` through `to`. `ordered` walks an index and stops.
    Top {
        input: Box<PhysOp>,
        from: BoundScalar,
        to: BoundScalar,
        by: Vec<u16>,
        ord: Option<u16>,
        ordered: bool,
    },
    Literal {
        rows: Vec<Vec<BoundScalar>>,
    },
    Empty,
    DeltaInsert {
        rel: RelId,
        input: Box<PhysOp>,
    },
    DeltaUnion {
        rel: RelId,
        input: Box<PhysOp>,
    },
    DeltaMinus {
        rel: RelId,
        input: Box<PhysOp>,
    },
    DeltaDelete {
        rel: RelId,
        input: Box<PhysOp>,
    },
    DeltaUpdate {
        rel: RelId,
        sets: Vec<(u16, BoundScalar)>,
        input: Box<PhysOp>,
    },
    Replace {
        rel: RelId,
        input: Box<PhysOp>,
    },
    MultiWrite {
        arms: Vec<PhysOp>,
    },
    WithRead {
        slot: u16,
    },
}

/// Plan `op`. The caller rewrites first. This pass does not fold or reorder predicates.
pub(crate) fn plan(op: &Op, catalog: &PhysCatalog) -> Result<PhysOp> {
    Planner {
        catalog,
        bindings: Vec::new(),
    }
    .plan_op(op)
}

/// `EXPLAIN` rows: logical preorder, then physical preorder. `step` starts at 1.
pub(crate) fn explain(
    logical: &Op,
    physical: &PhysOp,
    catalog: &PhysCatalog,
) -> Result<RelationValue> {
    let mut rows = Vec::new();
    let mut step = 1i64;
    walk_logical(logical, catalog, &mut step, &mut rows)?;
    walk_physical(physical, &mut step, &mut rows)?;
    RelationValue::try_new(explain_heading()?, rows)
}

/// The executor is a later pass. Every operator reports the same error.
pub(crate) fn execute(_plan: &PhysOp) -> Result<RelationValue> {
    Err(Error::new(
        ErrorKind::Unsupported("execute"),
        "physical execution is not implemented",
    ))
}

enum Binding {
    Once(Option<Box<PhysOp>>),
    Read { est: u64 },
}

struct Planner<'a> {
    catalog: &'a PhysCatalog,
    bindings: Vec<Binding>,
}

impl Planner<'_> {
    fn plan_op(&mut self, op: &Op) -> Result<PhysOp> {
        let heading = op.heading.clone();
        match &op.kind {
            OpKind::Get { rel } => self.plan_get(heading, *rel),
            OpKind::Literal { rows } => Ok(plan_literal(heading, rows)),
            OpKind::Dee => Ok(node(
                heading,
                Order::Keys(Vec::new()),
                1,
                PhysKind::Literal {
                    rows: vec![Vec::new()],
                },
            )),
            OpKind::Dum => Ok(empty_op(heading)),
            OpKind::Let { value, body } => self.plan_let(heading, value, body),
            OpKind::WithRef { slot } => self.plan_ref(heading, *slot),
            OpKind::Project { input, keep } => {
                let child = self.plan_op(input)?;
                Ok(self.plan_project(heading, &op.keys, child, keep))
            }
            OpKind::Restrict { input, pred } => self.plan_restrict(heading, input, &op.keys, pred),
            OpKind::Rename { input } => {
                let mut child = self.plan_op(input)?;
                child.heading = heading;
                Ok(child)
            }
            OpKind::Join { left, right, on } => self.plan_join(heading, left, right, on),
            OpKind::Times { left, right } => {
                let left = self.plan_op(left)?;
                let right = self.plan_op(right)?;
                let est = cost::product(left.est_rows, right.est_rows);
                Ok(node(
                    heading,
                    Order::None,
                    est,
                    PhysKind::NestedLoop {
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                ))
            }
            OpKind::Union(left, right) => self.plan_set(heading, left, right, SetOp::Union),
            OpKind::Minus(left, right) => self.plan_set(heading, left, right, SetOp::Minus),
            OpKind::Intersect(left, right) => self.plan_set(heading, left, right, SetOp::Intersect),
            OpKind::Matching { left, right, on } => self.plan_semi(heading, left, right, on, false),
            OpKind::NotMatching { left, right, on } => {
                self.plan_semi(heading, left, right, on, true)
            }
            OpKind::Extend { input, items } => {
                let child = self.plan_op(input)?;
                let order = child.order.clone();
                let est = child.est_rows;
                Ok(node(
                    heading,
                    order,
                    est,
                    PhysKind::Extend {
                        input: Box::new(child),
                        items: items.clone(),
                    },
                ))
            }
            OpKind::Summarize { input, group, aggs } => {
                let child = self.plan_op(input)?;
                Ok(self.plan_summarize(heading, child, group, aggs))
            }
            OpKind::TClose { input, from, to } => {
                let child = self.plan_op(input)?;
                let est = child.est_rows;
                Ok(node(
                    heading,
                    Order::None,
                    est,
                    PhysKind::TClose {
                        input: Box::new(child),
                        from: *from,
                        to: *to,
                    },
                ))
            }
            OpKind::Group { input, cols } => {
                let child = self.plan_op(input)?;
                let est = child.est_rows;
                Ok(node(
                    heading,
                    Order::None,
                    est,
                    PhysKind::Group {
                        input: Box::new(child),
                        cols: cols.clone(),
                    },
                ))
            }
            OpKind::Ungroup { input, attr } => {
                let child = self.plan_op(input)?;
                let est = child.est_rows;
                Ok(node(
                    heading,
                    Order::None,
                    est,
                    PhysKind::Ungroup {
                        input: Box::new(child),
                        attr: *attr,
                    },
                ))
            }
            OpKind::Wrap { input, cols } => {
                let child = self.plan_op(input)?;
                let est = child.est_rows;
                Ok(node(
                    heading,
                    Order::None,
                    est,
                    PhysKind::Wrap {
                        input: Box::new(child),
                        cols: cols.clone(),
                    },
                ))
            }
            OpKind::Unwrap { input, attr } => {
                let child = self.plan_op(input)?;
                let est = child.est_rows;
                Ok(node(
                    heading,
                    Order::None,
                    est,
                    PhysKind::Unwrap {
                        input: Box::new(child),
                        attr: *attr,
                    },
                ))
            }
            OpKind::Top {
                input,
                from,
                to,
                by,
                ord,
            } => self.plan_top(heading, input, from, to, by, *ord),
            OpKind::DeltaInsert { rel, input } => {
                self.plan_writer(heading, *rel, input, Writer::Insert)
            }
            OpKind::DeltaUnion { rel, input } => {
                self.plan_writer(heading, *rel, input, Writer::Union)
            }
            OpKind::DeltaMinus { rel, input } => {
                self.plan_writer(heading, *rel, input, Writer::Minus)
            }
            OpKind::DeltaDelete { rel, pred } => {
                let access = self.plan_access(heading.clone(), *rel, pred)?;
                let est = access.est_rows;
                Ok(node(
                    heading,
                    Order::None,
                    est,
                    PhysKind::DeltaDelete {
                        rel: *rel,
                        input: Box::new(access),
                    },
                ))
            }
            OpKind::DeltaUpdate { rel, pred, sets } => {
                let access = self.plan_access(heading.clone(), *rel, pred)?;
                let est = access.est_rows;
                Ok(node(
                    heading,
                    Order::None,
                    est,
                    PhysKind::DeltaUpdate {
                        rel: *rel,
                        sets: sets.clone(),
                        input: Box::new(access),
                    },
                ))
            }
            OpKind::Replace { rel, input } => {
                self.plan_writer(heading, *rel, input, Writer::Replace)
            }
            OpKind::MultiWrite { arms } => {
                let mut planned = Vec::with_capacity(arms.len());
                for arm in arms {
                    planned.push(self.plan_op(arm)?);
                }
                Ok(node(
                    heading,
                    Order::None,
                    0,
                    PhysKind::MultiWrite { arms: planned },
                ))
            }
        }
    }

    fn plan_top(
        &mut self,
        heading: Heading,
        input: &Op,
        from: &BoundScalar,
        to: &BoundScalar,
        by: &[u16],
        ord: Option<u16>,
    ) -> Result<PhysOp> {
        let mut child = self.plan_op(input)?;
        let ordered = self.order_top(input, &mut child, by, to)?;
        let order = if ordered {
            Order::Keys(by.to_vec())
        } else {
            Order::None
        };
        Ok(node(
            heading,
            order,
            estimate_top(child.est_rows, from, to),
            PhysKind::Top {
                input: Box::new(child),
                from: from.clone(),
                to: to.clone(),
                by: by.to_vec(),
                ord,
                ordered,
            },
        ))
    }

    /// An index whose tree order starts with `by` is walked and stopped at `to`.
    fn order_top(
        &self,
        input: &Op,
        child: &mut PhysOp,
        by: &[u16],
        to: &BoundScalar,
    ) -> Result<bool> {
        if self.index_orders(child, by)? {
            if let PhysKind::IndexScan { stop, .. } = &mut child.kind {
                *stop = Some(to.clone());
            }
            return Ok(true);
        }
        if scan_has_bounds(child) {
            return Ok(false);
        }
        let rel = match &input.kind {
            OpKind::Get { rel } => Some(*rel),
            _ => unbounded_rel(child),
        };
        let Some(rel) = rel else {
            return Ok(false);
        };
        let Some(scan) = self.prefix_scan(rel, &child.heading, by, to)? else {
            return Ok(false);
        };
        *child = scan;
        Ok(true)
    }

    fn index_orders(&self, child: &PhysOp, by: &[u16]) -> Result<bool> {
        let PhysKind::IndexScan { rel, index, .. } = &child.kind else {
            return Ok(false);
        };
        if ordered_on(&child.order, by) {
            return Ok(true);
        }
        let stat = self.catalog.get(*rel)?;
        let Some(found) = stat.indexes.iter().find(|item| item.id == *index) else {
            return Ok(false);
        };
        Ok(tree_order(stat, found).is_some_and(|order| is_prefix(&order, by)))
    }

    fn prefix_scan(
        &self,
        rel: RelId,
        heading: &Heading,
        by: &[u16],
        to: &BoundScalar,
    ) -> Result<Option<PhysOp>> {
        let stat = self.catalog.get(rel)?;
        let mut best: Option<&IndexStat> = None;
        for index in &stat.indexes {
            let Some(order) = tree_order(stat, index) else {
                continue;
            };
            if !is_prefix(&order, by) {
                continue;
            }
            let take = match best {
                None => true,
                Some(current) => index.clustered && !current.clustered,
            };
            if take {
                best = Some(index);
            }
        }
        let Some(index) = best else {
            return Ok(None);
        };
        let Some(order) = tree_order(stat, index) else {
            return Ok(None);
        };
        let mut scan = scan_node(
            heading.clone(),
            rel,
            index,
            &Bounds::open(),
            cost::scan(stat.cardinality),
        );
        scan.order = Order::Keys(order);
        if let PhysKind::IndexScan { stop, .. } = &mut scan.kind {
            *stop = Some(to.clone());
        }
        Ok(Some(scan))
    }

    fn plan_get(&self, heading: Heading, rel: RelId) -> Result<PhysOp> {
        let stat = self.catalog.get(rel)?;
        let index = clustered(stat)?;
        Ok(scan_node(
            heading,
            rel,
            index,
            &Bounds::open(),
            cost::scan(stat.cardinality),
        ))
    }

    fn plan_let(&mut self, heading: Heading, value: &Op, body: &Op) -> Result<PhysOp> {
        let value_plan = self.plan_op(value)?;
        let slot = u16::try_from(self.bindings.len()).map_err(|_| internal("with"))?;
        let uses = count_slot(body, slot);
        if uses == 1 {
            self.bindings
                .push(Binding::Once(Some(Box::new(value_plan))));
            let planned = self.plan_op(body);
            self.bindings.pop();
            planned
        } else {
            let est = value_plan.est_rows;
            self.bindings.push(Binding::Read { est });
            let planned = self.plan_op(body);
            self.bindings.pop();
            let body_plan = planned?;
            let body_est = body_plan.est_rows;
            Ok(node(
                heading,
                Order::None,
                body_est,
                PhysKind::Materialize {
                    input: Box::new(value_plan),
                    body: Box::new(body_plan),
                    slot,
                },
            ))
        }
    }

    fn plan_ref(&mut self, heading: Heading, slot: u16) -> Result<PhysOp> {
        let index = usize::from(slot);
        match self.bindings.get_mut(index) {
            Some(Binding::Once(plan)) => plan
                .take()
                .map(|plan| *plan)
                .ok_or_else(|| internal("with")),
            Some(Binding::Read { est }) => Ok(node(
                heading,
                Order::None,
                *est,
                PhysKind::WithRead { slot },
            )),
            None => Err(internal("with")),
        }
    }

    fn plan_restrict(
        &mut self,
        heading: Heading,
        input: &Op,
        keys: &Option<Vec<Vec<u16>>>,
        pred: &BoundBool,
    ) -> Result<PhysOp> {
        if contradiction(pred) {
            return Ok(empty_op(heading));
        }
        if tautology(pred) {
            let mut child = self.plan_op(input)?;
            child.heading = heading;
            return Ok(child);
        }
        if let Some(rel) = base_rel(input)
            && let Some(access) = self.index_access(heading.clone(), rel, pred)?
        {
            return Ok(access);
        }
        let child = self.plan_op(input)?;
        Ok(residual_filter(heading, child, pred.clone(), keys))
    }

    fn plan_access(&mut self, heading: Heading, rel: RelId, pred: &BoundBool) -> Result<PhysOp> {
        let get = Op {
            heading: heading.clone(),
            keys: None,
            kind: OpKind::Get { rel },
        };
        let restricted = Op {
            heading,
            keys: None,
            kind: OpKind::Restrict {
                input: Box::new(get),
                pred: pred.clone(),
            },
        };
        self.plan_op(&restricted)
    }

    fn plan_join(
        &mut self,
        heading: Heading,
        left: &Op,
        right: &Op,
        on: &[(u16, u16)],
    ) -> Result<PhysOp> {
        let mut left_plan = self.plan_op(left)?;
        let mut right_plan = self.plan_op(right)?;
        let est = join_est(&left_plan, &right_plan, on, &left.keys, &right.keys);
        if on.is_empty() {
            return Ok(node(
                heading,
                Order::None,
                est,
                PhysKind::NestedLoop {
                    left: Box::new(left_plan),
                    right: Box::new(right_plan),
                },
            ));
        }
        let left_key: Vec<u16> = on.iter().map(|(ord, _)| *ord).collect();
        let right_key: Vec<u16> = on.iter().map(|(_, ord)| *ord).collect();
        retarget_sort(self.catalog, &mut left_plan, &left_key);
        retarget_sort(self.catalog, &mut right_plan, &right_key);
        let hash_cost = cost::hash_join(left_plan.est_rows, right_plan.est_rows);
        let inl = self.best_inl(&left_plan, &right_plan, on);
        let merge = merge_keys(&left_plan.order, &right_plan.order, on);
        let use_inl = inl.as_ref().is_some_and(|side| side.cost < hash_cost);
        let use_merge =
            merge.is_some() && hash_cost <= inl.as_ref().map(|side| side.cost).unwrap_or(u64::MAX);
        // Merge wins a tie with hash. A strictly cheaper index nested loop wins over both.
        if use_inl && !use_merge {
            let side = inl.ok_or_else(|| internal("join"))?;
            return Ok(finish_inl(heading, est, side, left_plan, right_plan, on));
        }
        if use_merge {
            return Ok(node(
                heading,
                Order::Keys(merge.ok_or_else(|| internal("join"))?),
                est,
                PhysKind::MergeJoin {
                    left: Box::new(left_plan),
                    right: Box::new(right_plan),
                    on: on.to_vec(),
                },
            ));
        }
        let build_is_left = left_plan.est_rows <= right_plan.est_rows;
        let (build, probe) = if build_is_left {
            (left_plan, right_plan)
        } else {
            (right_plan, left_plan)
        };
        Ok(node(
            heading,
            Order::None,
            est,
            PhysKind::HashJoin {
                build: Box::new(build),
                probe: Box::new(probe),
                on: on.to_vec(),
                build_is_left,
            },
        ))
    }

    fn plan_set(&mut self, heading: Heading, left: &Op, right: &Op, kind: SetOp) -> Result<PhysOp> {
        let left = self.plan_op(left)?;
        let right = self.plan_op(right)?;
        let est = match kind {
            SetOp::Union => left.est_rows.saturating_add(right.est_rows),
            SetOp::Minus => left.est_rows,
            SetOp::Intersect => left.est_rows.min(right.est_rows),
        };
        if let Some(kind) = distinct_set(&left, &right, kind, self.catalog) {
            return Ok(node(heading, Order::None, est, kind));
        }
        let kind = match kind {
            SetOp::Union => PhysKind::HashUnion {
                left: Box::new(left),
                right: Box::new(right),
            },
            SetOp::Minus => PhysKind::HashMinus {
                left: Box::new(left),
                right: Box::new(right),
            },
            SetOp::Intersect => PhysKind::HashIntersect {
                left: Box::new(left),
                right: Box::new(right),
            },
        };
        Ok(node(heading, Order::None, est, kind))
    }

    fn plan_semi(
        &mut self,
        heading: Heading,
        left: &Op,
        right: &Op,
        on: &[(u16, u16)],
        anti: bool,
    ) -> Result<PhysOp> {
        let left_plan = self.plan_op(left)?;
        let right_plan = self.plan_op(right)?;
        let est = left_plan.est_rows;
        let order = left_plan.order.clone();
        if let Some(kind) = distinct_semi(&left_plan, &right_plan, on, anti, self.catalog) {
            return Ok(node(heading, order, est, kind));
        }
        if let Some(side) = self.inl_side(&right_plan, &left_plan, on, true) {
            let hash_cost = cost::hash_join(left_plan.est_rows, right_plan.est_rows);
            if side.cost < hash_cost {
                let kind = if anti {
                    PhysKind::IndexAnti {
                        outer: Box::new(left_plan),
                        rel: side.rel,
                        index: side.index,
                        key: side.key,
                        inner_attrs: side.inner_attrs,
                        lookup: side.lookup,
                    }
                } else {
                    PhysKind::IndexSemi {
                        outer: Box::new(left_plan),
                        rel: side.rel,
                        index: side.index,
                        key: side.key,
                        inner_attrs: side.inner_attrs,
                        lookup: side.lookup,
                    }
                };
                return Ok(node(heading, order, est, kind));
            }
        }
        let kind = if anti {
            PhysKind::HashAnti {
                outer: Box::new(left_plan),
                inner: Box::new(right_plan),
                on: on.to_vec(),
            }
        } else {
            PhysKind::HashSemi {
                outer: Box::new(left_plan),
                inner: Box::new(right_plan),
                on: on.to_vec(),
            }
        };
        Ok(node(heading, order, est, kind))
    }

    fn plan_writer(
        &mut self,
        heading: Heading,
        rel: RelId,
        input: &Op,
        kind: Writer,
    ) -> Result<PhysOp> {
        let input = self.plan_op(input)?;
        let est = input.est_rows;
        let kind = match kind {
            Writer::Insert => PhysKind::DeltaInsert {
                rel,
                input: Box::new(input),
            },
            Writer::Union => PhysKind::DeltaUnion {
                rel,
                input: Box::new(input),
            },
            Writer::Minus => PhysKind::DeltaMinus {
                rel,
                input: Box::new(input),
            },
            Writer::Replace => PhysKind::Replace {
                rel,
                input: Box::new(input),
            },
        };
        Ok(node(heading, Order::None, est, kind))
    }

    fn index_access(
        &self,
        heading: Heading,
        rel: RelId,
        pred: &BoundBool,
    ) -> Result<Option<PhysOp>> {
        let stat = self.catalog.get(rel)?;
        let pieces = flatten(pred);
        if pieces
            .iter()
            .any(|(_, piece)| matches!(piece, Piece::False))
        {
            return Ok(Some(empty_op(heading)));
        }
        let Some(candidate) = best_index(stat, &pieces) else {
            return Ok(None);
        };
        let mut residual = Vec::new();
        for (index, (pred, piece)) in pieces.iter().enumerate() {
            if candidate.used.contains(&index) {
                continue;
            }
            if !matches!(piece, Piece::True) {
                residual.push((*pred).clone());
            }
        }
        let unique_full = candidate.rank.0 == 2;
        let est = cost::restrict(stat.cardinality, unique_full, false);
        let access = if unique_full {
            let cost = cost::index_lookup(candidate.index.height, candidate.index.overflow);
            node(
                heading.clone(),
                Order::Keys(candidate.index.attrs.clone()),
                est,
                PhysKind::IndexLookup {
                    rel,
                    index: candidate.index.id,
                    key: candidate.eqs,
                    cost,
                },
            )
        } else {
            let bounds = bounds_of(&candidate.eqs, candidate.lower, candidate.upper);
            scan_node(heading.clone(), rel, &candidate.index, &bounds, est)
        };
        if let Some(pred) = and_all(residual) {
            let order = access.order.clone();
            Ok(Some(node(
                heading,
                order,
                est,
                PhysKind::Filter {
                    input: Box::new(access),
                    pred,
                },
            )))
        } else {
            Ok(Some(access))
        }
    }

    fn best_inl(&self, left: &PhysOp, right: &PhysOp, on: &[(u16, u16)]) -> Option<Inl> {
        let right_inner = self.inl_side(right, left, on, true);
        let left_inner = self.inl_side(left, right, on, false);
        match (right_inner, left_inner) {
            (Some(right_inner), Some(left_inner)) if right_inner.cost <= left_inner.cost => {
                Some(right_inner)
            }
            (Some(right_inner), None) => Some(right_inner),
            (_, other) => other,
        }
    }

    /// `inner` must be an unbounded index scan whose key has `on` as a prefix.
    fn inl_side(
        &self,
        inner: &PhysOp,
        outer: &PhysOp,
        on: &[(u16, u16)],
        outer_is_left: bool,
    ) -> Option<Inl> {
        let (rel, index) = plain_scan(inner, self.catalog)?;
        let (inner_ords, outer_ords): (Vec<u16>, Vec<u16>) = if outer_is_left {
            (
                on.iter().map(|(_, ord)| *ord).collect(),
                on.iter().map(|(ord, _)| *ord).collect(),
            )
        } else {
            (
                on.iter().map(|(ord, _)| *ord).collect(),
                on.iter().map(|(_, ord)| *ord).collect(),
            )
        };
        if inner_ords.is_empty() || inner_ords.len() > index.attrs.len() {
            return None;
        }
        if index.attrs[..inner_ords.len()] != inner_ords[..] {
            return None;
        }
        let lookup = index.unique && inner_ords.len() == index.attrs.len();
        let key = outer_ords
            .into_iter()
            .map(|ordinal| BoundScalar::Attr(AttrRef { input: 0, ordinal }))
            .collect();
        Some(Inl {
            cost: cost::index_nested_loop(outer.est_rows, index.height),
            outer_is_left,
            rel,
            index: index.id,
            key,
            inner_attrs: inner_ords,
            lookup,
        })
    }
}

#[derive(Clone, Copy)]
enum SetOp {
    Union,
    Minus,
    Intersect,
}

#[derive(Clone, Copy)]
enum Writer {
    Insert,
    Union,
    Minus,
    Replace,
}

struct Inl {
    cost: u64,
    outer_is_left: bool,
    rel: RelId,
    index: u32,
    key: Vec<BoundScalar>,
    inner_attrs: Vec<u16>,
    lookup: bool,
}

struct Bounds {
    start: Vec<BoundScalar>,
    start_inclusive: bool,
    end: Vec<BoundScalar>,
    end_inclusive: bool,
}

impl Bounds {
    fn open() -> Self {
        Self {
            start: Vec::new(),
            start_inclusive: true,
            end: Vec::new(),
            end_inclusive: true,
        }
    }
}

struct Candidate {
    rank: (u8, usize),
    index: IndexStat,
    eqs: Vec<BoundScalar>,
    lower: Option<(BoundScalar, bool)>,
    upper: Option<(BoundScalar, bool)>,
    used: Vec<usize>,
}

enum Piece {
    Eq {
        attr: u16,
        scalar: BoundScalar,
    },
    Lower {
        attr: u16,
        scalar: BoundScalar,
        inclusive: bool,
    },
    Upper {
        attr: u16,
        scalar: BoundScalar,
        inclusive: bool,
    },
    /// `attr STARTS_WITH literal`. `upper` is the exclusive byte successor.
    Prefix {
        attr: u16,
        lower: BoundScalar,
        upper: Option<BoundScalar>,
    },
    True,
    False,
    Other,
}

fn finish_inl(
    heading: Heading,
    est: u64,
    side: Inl,
    left_plan: PhysOp,
    right_plan: PhysOp,
    on: &[(u16, u16)],
) -> PhysOp {
    let order = if side.outer_is_left {
        left_plan.order.clone()
    } else {
        map_right_order(
            &right_plan.order,
            on,
            left_plan.heading.len(),
            &right_plan.heading,
        )
    };
    let outer = if side.outer_is_left {
        left_plan
    } else {
        right_plan
    };
    node(
        heading,
        order,
        est,
        PhysKind::IndexNestedLoop {
            outer: Box::new(outer),
            outer_is_left: side.outer_is_left,
            rel: side.rel,
            index: side.index,
            key: side.key,
            inner_attrs: side.inner_attrs,
            lookup: side.lookup,
        },
    )
}

fn plan_literal(heading: Heading, rows: &[Vec<BoundScalar>]) -> PhysOp {
    if rows.is_empty() {
        return empty_op(heading);
    }
    let est = u64::try_from(rows.len()).unwrap_or(u64::MAX);
    node(
        heading,
        Order::None,
        est,
        PhysKind::Literal {
            rows: rows.to_vec(),
        },
    )
}

impl Planner<'_> {
    fn plan_project(
        &self,
        heading: Heading,
        keys: &Option<Vec<Vec<u16>>>,
        child: PhysOp,
        keep: &[u16],
    ) -> PhysOp {
        let need_distinct = needs_distinct(keys);
        if need_distinct
            && let Some(scan) = distinct_scan(self.catalog, heading.clone(), &child, keep)
        {
            return scan;
        }
        plan_project_hash(heading, need_distinct, child, keep)
    }

    fn plan_summarize(
        &self,
        heading: Heading,
        child: PhysOp,
        group: &[u16],
        aggs: &[BoundAgg],
    ) -> PhysOp {
        if let Some(scan) = distinct_count(self.catalog, &heading, &child, group, aggs) {
            return scan;
        }
        let mut child = child;
        retarget_sort(self.catalog, &mut child, group);
        plan_summarize_hash(heading, child, group, aggs)
    }
}

fn plan_project_hash(heading: Heading, need_distinct: bool, child: PhysOp, keep: &[u16]) -> PhysOp {
    let est = if need_distinct {
        cost::distinct(child.est_rows)
    } else {
        child.est_rows
    };
    let order = if need_distinct {
        Order::None
    } else {
        remap_order(&child.order, keep)
    };
    node(
        heading,
        order,
        est,
        PhysKind::Project {
            input: Box::new(child),
            keep: keep.to_vec(),
            need_distinct,
        },
    )
}

fn plan_summarize_hash(
    heading: Heading,
    child: PhysOp,
    group: &[u16],
    aggs: &[BoundAgg],
) -> PhysOp {
    let est = if group.is_empty() {
        1
    } else if child.est_rows == 0 {
        0
    } else {
        (child.est_rows / 2).max(1)
    };
    if ordered_on(&child.order, group) {
        let order = output_group_order(group.len());
        node(
            heading,
            order,
            est,
            PhysKind::StreamAggregate {
                input: Box::new(child),
                group: group.to_vec(),
                aggs: aggs.to_vec(),
            },
        )
    } else {
        node(
            heading,
            Order::None,
            est,
            PhysKind::HashAggregate {
                input: Box::new(child),
                group: group.to_vec(),
                aggs: aggs.to_vec(),
            },
        )
    }
}

fn join_est(
    left: &PhysOp,
    right: &PhysOp,
    on: &[(u16, u16)],
    left_keys: &Option<Vec<Vec<u16>>>,
    right_keys: &Option<Vec<Vec<u16>>>,
) -> u64 {
    if on.is_empty() {
        return cost::product(left.est_rows, right.est_rows);
    }
    let left_shared: BTreeSet<u16> = on.iter().map(|(ord, _)| *ord).collect();
    let right_shared: BTreeSet<u16> = on.iter().map(|(_, ord)| *ord).collect();
    cost::join(
        left.est_rows,
        right.est_rows,
        key_covered(left_keys, &left_shared),
        key_covered(right_keys, &right_shared),
    )
}

fn residual_filter(
    heading: Heading,
    child: PhysOp,
    pred: BoundBool,
    keys: &Option<Vec<Vec<u16>>>,
) -> PhysOp {
    let est = cost::restrict(child.est_rows, covers_unique(keys, &pred), false);
    let order = child.order.clone();
    node(
        heading,
        order,
        est,
        PhysKind::Filter {
            input: Box::new(child),
            pred,
        },
    )
}

fn best_index(stat: &RelStat, pieces: &[(&BoundBool, Piece)]) -> Option<Candidate> {
    let mut best: Option<Candidate> = None;
    for index in &stat.indexes {
        let Some(candidate) = score_index(index, pieces) else {
            continue;
        };
        if best.as_ref().is_none_or(|old| better(&candidate, old)) {
            best = Some(candidate);
        }
    }
    best
}

fn better(new: &Candidate, old: &Candidate) -> bool {
    if new.rank != old.rank {
        return new.rank > old.rank;
    }
    match (new.index.clustered, old.index.clustered) {
        (true, false) => true,
        (false, true) => false,
        _ => new.index.id < old.index.id,
    }
}

fn score_index(index: &IndexStat, pieces: &[(&BoundBool, Piece)]) -> Option<Candidate> {
    if index.distinct {
        return None;
    }
    let mut eqs = Vec::new();
    let mut lower = None;
    let mut upper = None;
    let mut used = Vec::new();
    for attr in &index.attrs {
        if let Some((pos, scalar)) = find_eq(pieces, *attr, &used) {
            eqs.push(scalar);
            used.push(pos);
            continue;
        }
        if let Some((pos, scalar, end)) = find_prefix(pieces, *attr, &used) {
            lower = Some((scalar, true));
            if let Some(end) = end {
                upper = Some((end, false));
                used.push(pos);
            }
            break;
        }
        let low = find_bound(pieces, *attr, &used, true);
        let high = find_bound(pieces, *attr, &used, false);
        if low.is_none() && high.is_none() {
            break;
        }
        if let Some((pos, scalar, inclusive)) = low {
            lower = Some((scalar, inclusive));
            used.push(pos);
        }
        if let Some((pos, scalar, inclusive)) = high {
            upper = Some((scalar, inclusive));
            used.push(pos);
        }
        break;
    }
    let rank = if index.unique
        && !index.attrs.is_empty()
        && eqs.len() == index.attrs.len()
        && lower.is_none()
        && upper.is_none()
    {
        (2, eqs.len())
    } else if !eqs.is_empty() {
        (1, eqs.len())
    } else if lower.is_some() || upper.is_some() {
        (0, 0)
    } else {
        return None;
    };
    Some(Candidate {
        rank,
        index: index.clone(),
        eqs,
        lower,
        upper,
        used,
    })
}

fn find_eq(
    pieces: &[(&BoundBool, Piece)],
    attr: u16,
    used: &[usize],
) -> Option<(usize, BoundScalar)> {
    pieces.iter().enumerate().find_map(|(pos, (_, piece))| {
        if used.contains(&pos) {
            return None;
        }
        match piece {
            Piece::Eq {
                attr: found,
                scalar,
            } if *found == attr => Some((pos, scalar.clone())),
            _ => None,
        }
    })
}

fn find_bound(
    pieces: &[(&BoundBool, Piece)],
    attr: u16,
    used: &[usize],
    lower: bool,
) -> Option<(usize, BoundScalar, bool)> {
    pieces.iter().enumerate().find_map(|(pos, (_, piece))| {
        if used.contains(&pos) {
            return None;
        }
        match piece {
            Piece::Lower {
                attr: found,
                scalar,
                inclusive,
            } if lower && *found == attr => Some((pos, scalar.clone(), *inclusive)),
            Piece::Upper {
                attr: found,
                scalar,
                inclusive,
            } if !lower && *found == attr => Some((pos, scalar.clone(), *inclusive)),
            _ => None,
        }
    })
}

fn bounds_of(
    eqs: &[BoundScalar],
    lower: Option<(BoundScalar, bool)>,
    upper: Option<(BoundScalar, bool)>,
) -> Bounds {
    let mut start = eqs.to_vec();
    let mut end = eqs.to_vec();
    let mut start_inclusive = true;
    let mut end_inclusive = true;
    if let Some((scalar, inclusive)) = lower {
        start.push(scalar);
        start_inclusive = inclusive;
    }
    if let Some((scalar, inclusive)) = upper {
        end.push(scalar);
        end_inclusive = inclusive;
    }
    Bounds {
        start,
        start_inclusive,
        end,
        end_inclusive,
    }
}

fn flatten(pred: &BoundBool) -> Vec<(&BoundBool, Piece)> {
    let mut out = Vec::new();
    flatten_into(pred, &mut out);
    out
}

fn flatten_into<'a>(pred: &'a BoundBool, out: &mut Vec<(&'a BoundBool, Piece)>) {
    if let BoundBool::And(left, right) = pred {
        flatten_into(left, out);
        flatten_into(right, out);
    } else {
        out.push((pred, classify(pred)));
    }
}

fn classify(pred: &BoundBool) -> Piece {
    match pred {
        BoundBool::Lit(true) => Piece::True,
        BoundBool::Lit(false) => Piece::False,
        BoundBool::Cmp(left, op, right) => classify_cmp(left, *op, right),
        BoundBool::StartsWith(left, right) => classify_prefix(left, right),
        _ => Piece::Other,
    }
}

/// A literal prefix is `[prefix, successor)`. No successor leaves the test as a residual
/// and still supplies the inclusive lower bound. An empty prefix and a parameter stay residuals.
fn classify_prefix(left: &BoundScalar, right: &BoundScalar) -> Piece {
    let BoundScalar::Attr(attr) = left else {
        return Piece::Other;
    };
    if attr.input != 0 {
        return Piece::Other;
    }
    let BoundScalar::Lit(value) = right else {
        return Piece::Other;
    };
    let bytes = match value {
        Value::Text(text) => text.as_bytes(),
        Value::Bytes(raw) => raw.as_slice(),
        _ => return Piece::Other,
    };
    if bytes.is_empty() {
        return Piece::Other;
    }
    let upper = prefix_successor(bytes).map(|next| BoundScalar::Lit(Value::Bytes(next)));
    Piece::Prefix {
        attr: attr.ordinal,
        lower: right.clone(),
        upper,
    }
}

/// Next byte string in unsigned order, dropping trailing `0xFF`. `None` when every byte is `0xFF`.
fn prefix_successor(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    while let Some(last) = out.pop() {
        if last != 0xFF {
            out.push(last + 1);
            return Some(out);
        }
    }
    None
}

fn find_prefix(
    pieces: &[(&BoundBool, Piece)],
    attr: u16,
    used: &[usize],
) -> Option<(usize, BoundScalar, Option<BoundScalar>)> {
    pieces.iter().enumerate().find_map(|(pos, (_, piece))| {
        if used.contains(&pos) {
            return None;
        }
        match piece {
            Piece::Prefix {
                attr: found,
                lower,
                upper,
            } if *found == attr => Some((pos, lower.clone(), upper.clone())),
            _ => None,
        }
    })
}

fn classify_cmp(left: &BoundScalar, op: CmpOp, right: &BoundScalar) -> Piece {
    match (left, op, right) {
        (BoundScalar::Attr(attr), CmpOp::Eq, scalar) if attr.input == 0 && is_bound(scalar) => {
            Piece::Eq {
                attr: attr.ordinal,
                scalar: scalar.clone(),
            }
        }
        (scalar, CmpOp::Eq, BoundScalar::Attr(attr)) if attr.input == 0 && is_bound(scalar) => {
            Piece::Eq {
                attr: attr.ordinal,
                scalar: scalar.clone(),
            }
        }
        (BoundScalar::Attr(attr), CmpOp::Gt, scalar) if attr.input == 0 && is_bound(scalar) => {
            Piece::Lower {
                attr: attr.ordinal,
                scalar: scalar.clone(),
                inclusive: false,
            }
        }
        (BoundScalar::Attr(attr), CmpOp::Ge, scalar) if attr.input == 0 && is_bound(scalar) => {
            Piece::Lower {
                attr: attr.ordinal,
                scalar: scalar.clone(),
                inclusive: true,
            }
        }
        (BoundScalar::Attr(attr), CmpOp::Lt, scalar) if attr.input == 0 && is_bound(scalar) => {
            Piece::Upper {
                attr: attr.ordinal,
                scalar: scalar.clone(),
                inclusive: false,
            }
        }
        (BoundScalar::Attr(attr), CmpOp::Le, scalar) if attr.input == 0 && is_bound(scalar) => {
            Piece::Upper {
                attr: attr.ordinal,
                scalar: scalar.clone(),
                inclusive: true,
            }
        }
        (scalar, CmpOp::Lt, BoundScalar::Attr(attr)) if attr.input == 0 && is_bound(scalar) => {
            Piece::Lower {
                attr: attr.ordinal,
                scalar: scalar.clone(),
                inclusive: false,
            }
        }
        (scalar, CmpOp::Le, BoundScalar::Attr(attr)) if attr.input == 0 && is_bound(scalar) => {
            Piece::Lower {
                attr: attr.ordinal,
                scalar: scalar.clone(),
                inclusive: true,
            }
        }
        (scalar, CmpOp::Gt, BoundScalar::Attr(attr)) if attr.input == 0 && is_bound(scalar) => {
            Piece::Upper {
                attr: attr.ordinal,
                scalar: scalar.clone(),
                inclusive: false,
            }
        }
        (scalar, CmpOp::Ge, BoundScalar::Attr(attr)) if attr.input == 0 && is_bound(scalar) => {
            Piece::Upper {
                attr: attr.ordinal,
                scalar: scalar.clone(),
                inclusive: true,
            }
        }
        _ => Piece::Other,
    }
}

fn is_bound(scalar: &BoundScalar) -> bool {
    match scalar {
        BoundScalar::Lit(_) | BoundScalar::Param(_) => true,
        // `Sno("S1")` and `Sno($1)` are constants. The lookup evaluates them.
        BoundScalar::Selector { arg, .. } => is_bound(arg),
        _ => false,
    }
}

fn and_all(preds: Vec<BoundBool>) -> Option<BoundBool> {
    let mut iter = preds.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |acc, next| {
        BoundBool::And(Box::new(acc), Box::new(next))
    }))
}

fn contradiction(pred: &BoundBool) -> bool {
    match pred {
        BoundBool::Lit(false) => true,
        BoundBool::And(left, right) => contradiction(left) || contradiction(right),
        _ => false,
    }
}

fn tautology(pred: &BoundBool) -> bool {
    match pred {
        BoundBool::Lit(true) => true,
        BoundBool::And(left, right) => tautology(left) && tautology(right),
        _ => false,
    }
}

fn covers_unique(keys: &Option<Vec<Vec<u16>>>, pred: &BoundBool) -> bool {
    let Some(keys) = keys else {
        return false;
    };
    let eqs = eq_set(pred);
    keys.iter()
        .any(|key| key.iter().all(|ord| eqs.contains(ord)))
}

fn eq_set(pred: &BoundBool) -> BTreeSet<u16> {
    let mut out = BTreeSet::new();
    eq_ords(pred, &mut out);
    out
}

fn eq_ords(pred: &BoundBool, out: &mut BTreeSet<u16>) {
    match pred {
        BoundBool::And(left, right) => {
            eq_ords(left, out);
            eq_ords(right, out);
        }
        BoundBool::Cmp(left, CmpOp::Eq, right) => {
            if let Some(ord) = cmp_attr(left, right) {
                out.insert(ord);
            }
        }
        _ => {}
    }
}

fn cmp_attr(left: &BoundScalar, right: &BoundScalar) -> Option<u16> {
    match (left, right) {
        (BoundScalar::Attr(attr), scalar) if attr.input == 0 && is_bound(scalar) => {
            Some(attr.ordinal)
        }
        (scalar, BoundScalar::Attr(attr)) if attr.input == 0 && is_bound(scalar) => {
            Some(attr.ordinal)
        }
        _ => None,
    }
}

fn key_covered(keys: &Option<Vec<Vec<u16>>>, shared: &BTreeSet<u16>) -> bool {
    keys.as_ref().is_some_and(|keys| {
        keys.iter()
            .any(|key| key.iter().all(|ord| shared.contains(ord)))
    })
}

fn needs_distinct(keys: &Option<Vec<Vec<u16>>>) -> bool {
    !keys.as_ref().is_some_and(|keys| !keys.is_empty())
}

struct BaseCols {
    rel: RelId,
    ords: Vec<u16>,
}

fn base_columns(op: &PhysOp, catalog: &PhysCatalog) -> Option<BaseCols> {
    match &op.kind {
        PhysKind::DistinctScan { rel, index, from } => {
            let found = catalog
                .rels
                .get(rel)?
                .indexes
                .iter()
                .find(|item| item.id == *index && item.distinct)?;
            let mut ords = Vec::with_capacity(from.len());
            for pos in from {
                ords.push(*found.attrs.get(usize::from(*pos))?);
            }
            Some(BaseCols { rel: *rel, ords })
        }
        PhysKind::Project { input, keep, .. } => {
            let inner = base_columns(input, catalog)?;
            let mut ords = Vec::with_capacity(keep.len());
            for ord in keep {
                ords.push(*inner.ords.get(usize::from(*ord))?);
            }
            Some(BaseCols {
                rel: inner.rel,
                ords,
            })
        }
        PhysKind::IndexScan {
            rel,
            index,
            start,
            end,
            ..
        } if start.is_empty() && end.is_empty() => {
            let found = catalog
                .rels
                .get(rel)?
                .indexes
                .iter()
                .find(|item| item.id == *index)?;
            if !found.clustered || found.distinct {
                return None;
            }
            let ords = (0..op.heading.len())
                .map(|ord| u16::try_from(ord).ok())
                .collect::<Option<Vec<_>>>()?;
            Some(BaseCols { rel: *rel, ords })
        }
        _ => None,
    }
}

struct DistinctHit {
    rel: RelId,
    index: u32,
    groups: u64,
    key: Vec<u16>,
    from: Vec<u16>,
}

fn distinct_hit(op: &PhysOp, catalog: &PhysCatalog) -> Option<DistinctHit> {
    let PhysKind::DistinctScan { rel, index, from } = &op.kind else {
        return None;
    };
    let found = catalog
        .rels
        .get(rel)?
        .indexes
        .iter()
        .find(|item| item.id == *index && item.distinct)?;
    let mut key = Vec::with_capacity(found.attrs.len());
    for pos in 0..found.attrs.len() {
        let pos = u16::try_from(pos).ok()?;
        let output = from.iter().position(|item| *item == pos)?;
        key.push(u16::try_from(output).ok()?);
    }
    Some(DistinctHit {
        rel: *rel,
        index: *index,
        groups: found.groups,
        key,
        from: from.clone(),
    })
}

fn same_attrs(index: &[u16], ords: &[u16]) -> bool {
    index.len() == ords.len()
        && index.iter().all(|attr| ords.contains(attr))
        && ords.iter().all(|attr| index.contains(attr))
}

fn distinct_scan(
    catalog: &PhysCatalog,
    heading: Heading,
    child: &PhysOp,
    keep: &[u16],
) -> Option<PhysOp> {
    let inner = base_columns(child, catalog)?;
    let mut ords = Vec::with_capacity(keep.len());
    for ord in keep {
        ords.push(*inner.ords.get(usize::from(*ord))?);
    }
    let index = catalog
        .rels
        .get(&inner.rel)?
        .indexes
        .iter()
        .find(|index| index.distinct && same_attrs(&index.attrs, &ords))?;
    let mut from = Vec::with_capacity(ords.len());
    for ord in &ords {
        let pos = index.attrs.iter().position(|attr| attr == ord)?;
        from.push(u16::try_from(pos).ok()?);
    }
    Some(node(
        heading,
        Order::None,
        index.groups,
        PhysKind::DistinctScan {
            rel: inner.rel,
            index: index.id,
            from,
        },
    ))
}

fn distinct_count(
    catalog: &PhysCatalog,
    heading: &Heading,
    child: &PhysOp,
    group: &[u16],
    aggs: &[BoundAgg],
) -> Option<PhysOp> {
    if group.is_empty() || child.est_rows == 0 || aggs.is_empty() {
        return None;
    }
    if aggs
        .iter()
        .any(|agg| agg.func != AggFunc::Count || agg.arg.is_some())
    {
        return None;
    }
    let base = base_columns(child, catalog)?;
    let mut ords = Vec::with_capacity(group.len());
    for ord in group {
        ords.push(*base.ords.get(usize::from(*ord))?);
    }
    let index = catalog
        .rels
        .get(&base.rel)?
        .indexes
        .iter()
        .find(|index| index.distinct && same_attrs(&index.attrs, &ords))?;
    let mut from = Vec::with_capacity(ords.len());
    for ord in &ords {
        let pos = index.attrs.iter().position(|attr| attr == ord)?;
        from.push(u16::try_from(pos).ok()?);
    }
    Some(node(
        heading.clone(),
        Order::None,
        index.groups,
        PhysKind::DistinctCount {
            rel: base.rel,
            index: index.id,
            from,
            aggs: aggs.len(),
        },
    ))
}

fn distinct_set(
    left: &PhysOp,
    right: &PhysOp,
    kind: SetOp,
    catalog: &PhysCatalog,
) -> Option<PhysKind> {
    let left_hit = distinct_hit(left, catalog);
    let right_hit = distinct_hit(right, catalog);
    match kind {
        SetOp::Union => {
            let left_est = left_hit
                .as_ref()
                .map(|hit| hit.groups)
                .unwrap_or(left.est_rows);
            let right_est = right_hit
                .as_ref()
                .map(|hit| hit.groups)
                .unwrap_or(right.est_rows);
            if let Some(hit) = right_hit.filter(|hit| hit.groups >= left_est) {
                return Some(PhysKind::DistinctUnion {
                    kept: Box::new(left.clone()),
                    rel: hit.rel,
                    index: hit.index,
                    key: hit.key,
                    from: hit.from,
                });
            }
            let hit = left_hit.filter(|hit| hit.groups >= right_est)?;
            Some(PhysKind::DistinctUnion {
                kept: Box::new(right.clone()),
                rel: hit.rel,
                index: hit.index,
                key: hit.key,
                from: hit.from,
            })
        }
        SetOp::Minus => {
            let hit = right_hit?;
            Some(probe(left, hit, false))
        }
        SetOp::Intersect => {
            if let Some(hit) = right_hit {
                return Some(probe(left, hit, true));
            }
            Some(probe(right, left_hit?, true))
        }
    }
}

fn probe(outer: &PhysOp, hit: DistinctHit, emit_when_present: bool) -> PhysKind {
    PhysKind::DistinctProbe {
        outer: Box::new(outer.clone()),
        rel: hit.rel,
        index: hit.index,
        key: hit.key,
        emit_when_present,
    }
}

fn distinct_semi(
    left: &PhysOp,
    right: &PhysOp,
    on: &[(u16, u16)],
    anti: bool,
    catalog: &PhysCatalog,
) -> Option<PhysKind> {
    if on.is_empty() {
        return None;
    }
    let base = base_columns(right, catalog)?;
    let mut ords = Vec::with_capacity(on.len());
    for (_, ord) in on {
        ords.push(*base.ords.get(usize::from(*ord))?);
    }
    let index = catalog
        .rels
        .get(&base.rel)?
        .indexes
        .iter()
        .find(|index| index.distinct && same_attrs(&index.attrs, &ords))?;
    let mut key = Vec::with_capacity(index.attrs.len());
    for attr in &index.attrs {
        let pair = on
            .iter()
            .find(|(_, ord)| base.ords.get(usize::from(*ord)).copied() == Some(*attr))?;
        key.push(pair.0);
    }
    Some(PhysKind::DistinctProbe {
        outer: Box::new(left.clone()),
        rel: base.rel,
        index: index.id,
        key,
        emit_when_present: !anti,
    })
}

fn base_rel(op: &Op) -> Option<RelId> {
    match &op.kind {
        OpKind::Get { rel } => Some(*rel),
        OpKind::Rename { input } => base_rel(input),
        _ => None,
    }
}

fn clustered(stat: &RelStat) -> Result<&IndexStat> {
    stat.indexes
        .iter()
        .find(|index| index.clustered)
        .ok_or_else(|| internal("index"))
}

fn plain_scan<'a>(op: &PhysOp, catalog: &'a PhysCatalog) -> Option<(RelId, &'a IndexStat)> {
    let PhysKind::IndexScan {
        rel,
        index,
        start,
        end,
        ..
    } = &op.kind
    else {
        return None;
    };
    if !start.is_empty() || !end.is_empty() {
        return None;
    }
    let stat = catalog.rels.get(rel)?;
    let found = stat.indexes.iter().find(|item| item.id == *index)?;
    if found.distinct {
        return None;
    }
    Some((*rel, found))
}

/// Replace an unbounded clustered scan with a sort index whose tree order starts with `needed`.
fn retarget_sort(catalog: &PhysCatalog, child: &mut PhysOp, needed: &[u16]) {
    if needed.is_empty() || ordered_on(&child.order, needed) {
        return;
    }
    if needed.iter().collect::<BTreeSet<_>>().len() != needed.len() {
        return;
    }
    let PhysKind::IndexScan {
        rel,
        index,
        start,
        end,
        stop,
        ..
    } = &child.kind
    else {
        return;
    };
    if !start.is_empty() || !end.is_empty() || stop.is_some() {
        return;
    }
    let Ok(stat) = catalog.get(*rel) else {
        return;
    };
    let Some(current) = stat.indexes.iter().find(|item| item.id == *index) else {
        return;
    };
    if !current.clustered {
        return;
    }
    let mut best: Option<&IndexStat> = None;
    for item in &stat.indexes {
        if !item.sort {
            continue;
        }
        let Some(order) = tree_order(stat, item) else {
            continue;
        };
        if !is_prefix(&order, needed) {
            continue;
        }
        let take = match best {
            None => true,
            Some(old) => {
                item.attrs.len() < old.attrs.len()
                    || (item.attrs.len() == old.attrs.len() && item.id < old.id)
            }
        };
        if take {
            best = Some(item);
        }
    }
    let Some(found) = best else {
        return;
    };
    let Some(order) = tree_order(stat, found) else {
        return;
    };
    let heading = child.heading.clone();
    let est = child.est_rows;
    let rel = *rel;
    *child = scan_node(heading, rel, found, &Bounds::open(), est);
    child.order = Order::Keys(order);
}

fn scan_node(heading: Heading, rel: RelId, index: &IndexStat, bounds: &Bounds, est: u64) -> PhysOp {
    node(
        heading,
        Order::Keys(index.attrs.clone()),
        est,
        PhysKind::IndexScan {
            rel,
            index: index.id,
            start: bounds.start.clone(),
            start_inclusive: bounds.start_inclusive,
            end: bounds.end.clone(),
            end_inclusive: bounds.end_inclusive,
            stop: None,
        },
    )
}

fn node(heading: Heading, order: Order, est_rows: u64, kind: PhysKind) -> PhysOp {
    PhysOp {
        heading,
        order,
        est_rows,
        kind,
    }
}

fn empty_op(heading: Heading) -> PhysOp {
    node(heading, Order::Empty, 0, PhysKind::Empty)
}

fn estimate_top(rows: u64, from: &BoundScalar, to: &BoundScalar) -> u64 {
    let (BoundScalar::Lit(Value::Int(start)), BoundScalar::Lit(Value::Int(end))) = (from, to)
    else {
        return rows;
    };
    if *start < 0 || *end < *start {
        return rows;
    }
    let kept = u64::try_from(*end - *start).unwrap_or(u64::MAX);
    rows.min(kept)
}

fn scan_has_bounds(op: &PhysOp) -> bool {
    match &op.kind {
        PhysKind::IndexScan { start, end, .. } => !start.is_empty() || !end.is_empty(),
        _ => false,
    }
}

fn unbounded_rel(op: &PhysOp) -> Option<RelId> {
    match &op.kind {
        PhysKind::IndexScan {
            rel, start, end, ..
        } if start.is_empty() && end.is_empty() => Some(*rel),
        _ => None,
    }
}

fn tree_order(stat: &RelStat, index: &IndexStat) -> Option<Vec<u16>> {
    if index.distinct {
        return None;
    }
    if index.clustered {
        return Some(index.attrs.clone());
    }
    let clustered = stat.indexes.iter().find(|item| item.clustered)?;
    let mut order = index.attrs.clone();
    for ordinal in &clustered.attrs {
        if !order.contains(ordinal) {
            order.push(*ordinal);
        }
    }
    Some(order)
}

fn is_prefix(order: &[u16], by: &[u16]) -> bool {
    order.len() >= by.len() && order[..by.len()] == *by
}

fn ordered_on(order: &Order, key: &[u16]) -> bool {
    match order {
        Order::Empty => true,
        Order::None => false,
        Order::Keys(keys) => keys.len() >= key.len() && keys[..key.len()] == *key,
    }
}

fn remap_order(order: &Order, keep: &[u16]) -> Order {
    match order {
        Order::Empty => Order::Empty,
        Order::None => Order::None,
        Order::Keys(keys) => {
            let mut mapped = Vec::new();
            for ord in keys {
                let Some(pos) = keep.iter().position(|item| item == ord) else {
                    break;
                };
                let Ok(pos) = u16::try_from(pos) else {
                    return Order::None;
                };
                mapped.push(pos);
            }
            if mapped.is_empty() && !keys.is_empty() {
                Order::None
            } else {
                Order::Keys(mapped)
            }
        }
    }
}

fn output_group_order(width: usize) -> Order {
    let mut keys = Vec::with_capacity(width);
    for ord in 0..width {
        let Ok(ord) = u16::try_from(ord) else {
            return Order::None;
        };
        keys.push(ord);
    }
    Order::Keys(keys)
}

fn merge_keys(left: &Order, right: &Order, on: &[(u16, u16)]) -> Option<Vec<u16>> {
    let left_needed: BTreeSet<u16> = on.iter().map(|(ord, _)| *ord).collect();
    let right_needed: BTreeSet<u16> = on.iter().map(|(_, ord)| *ord).collect();
    if left_needed.len() != on.len() || right_needed.len() != on.len() {
        return None;
    }
    match (left, right) {
        (Order::None, _) | (_, Order::None) => None,
        (Order::Empty, Order::Empty) => Some(on.iter().map(|(ord, _)| *ord).collect()),
        (Order::Empty, _) => {
            let right_seq = prefix(right, &right_needed)?;
            map_through(&right_seq, on, false)
        }
        (_, Order::Empty) => prefix(left, &left_needed),
        _ => {
            let left_seq = prefix(left, &left_needed)?;
            let right_seq = prefix(right, &right_needed)?;
            let aligned = left_seq
                .iter()
                .zip(&right_seq)
                .all(|(left, right)| on.iter().any(|(ol, or)| ol == left && or == right));
            if aligned { Some(left_seq) } else { None }
        }
    }
}

fn prefix(order: &Order, needed: &BTreeSet<u16>) -> Option<Vec<u16>> {
    let Order::Keys(keys) = order else {
        return None;
    };
    if needed.is_empty() || keys.len() < needed.len() {
        return None;
    }
    let seq = keys[..needed.len()].to_vec();
    let have: BTreeSet<u16> = seq.iter().copied().collect();
    if have == *needed { Some(seq) } else { None }
}

fn map_through(seq: &[u16], on: &[(u16, u16)], from_left: bool) -> Option<Vec<u16>> {
    let mut out = Vec::with_capacity(seq.len());
    for ord in seq {
        let found = if from_left {
            on.iter()
                .find(|(left, _)| left == ord)
                .map(|(_, right)| *right)
        } else {
            on.iter()
                .find(|(_, right)| right == ord)
                .map(|(left, _)| *left)
        };
        out.push(found?);
    }
    Some(out)
}

fn map_right_order(order: &Order, on: &[(u16, u16)], left_len: usize, right: &Heading) -> Order {
    match order {
        Order::None => Order::None,
        Order::Empty => Order::Empty,
        Order::Keys(keys) => {
            let right_only = right_only(right, on);
            let mut mapped = Vec::new();
            for ord in keys {
                if let Some((left, _)) = on.iter().find(|(_, right)| right == ord) {
                    mapped.push(*left);
                    continue;
                }
                let Some(pos) = right_only.iter().position(|item| item == ord) else {
                    return Order::None;
                };
                let Ok(out) = u16::try_from(left_len + pos) else {
                    return Order::None;
                };
                mapped.push(out);
            }
            Order::Keys(mapped)
        }
    }
}

fn right_only(heading: &Heading, on: &[(u16, u16)]) -> Vec<u16> {
    let shared: BTreeSet<u16> = on.iter().map(|(_, ord)| *ord).collect();
    heading
        .attrs()
        .iter()
        .map(|attr| attr.ordinal)
        .filter(|ord| !shared.contains(ord))
        .collect()
}

fn count_slot(op: &Op, slot: u16) -> usize {
    match &op.kind {
        OpKind::WithRef { slot: found } => usize::from(*found == slot),
        OpKind::Let { value, body } => count_slot(value, slot) + count_slot(body, slot),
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
        | OpKind::Replace { input, .. } => count_slot(input, slot),
        OpKind::Join { left, right, .. }
        | OpKind::Times { left, right }
        | OpKind::Matching { left, right, .. }
        | OpKind::NotMatching { left, right, .. } => {
            count_slot(left, slot) + count_slot(right, slot)
        }
        OpKind::Union(left, right)
        | OpKind::Minus(left, right)
        | OpKind::Intersect(left, right) => count_slot(left, slot) + count_slot(right, slot),
        OpKind::MultiWrite { arms } => arms.iter().map(|arm| count_slot(arm, slot)).sum(),
        OpKind::Get { .. }
        | OpKind::Literal { .. }
        | OpKind::Dee
        | OpKind::Dum
        | OpKind::DeltaDelete { .. }
        | OpKind::DeltaUpdate { .. } => 0,
    }
}

fn explain_heading() -> Result<Heading> {
    Heading::try_new(vec![
        (Ident::new("step")?, named("Int")),
        (Ident::new("kind")?, named("Text")),
        (Ident::new("operator")?, named("Text")),
        (Ident::new("detail")?, named("Text")),
        (Ident::new("est_rows")?, named("Int")),
    ])
}

fn named(name: &'static str) -> TypeRef {
    TypeRef::named(Ident::builtin(name))
}

fn walk_logical(
    op: &Op,
    catalog: &PhysCatalog,
    step: &mut i64,
    rows: &mut Vec<Tuple>,
) -> Result<()> {
    push_row(
        step,
        "logical",
        logical_name(&op.kind),
        logical_detail(op),
        logical_est(op, catalog),
        rows,
    )?;
    for child in logical_children(op) {
        walk_logical(child, catalog, step, rows)?;
    }
    Ok(())
}

fn walk_physical(op: &PhysOp, step: &mut i64, rows: &mut Vec<Tuple>) -> Result<()> {
    push_row(
        step,
        "physical",
        kind_name(&op.kind),
        detail(op),
        op.est_rows,
        rows,
    )?;
    for child in children(op) {
        walk_physical(child, step, rows)?;
    }
    Ok(())
}

fn push_row(
    step: &mut i64,
    kind: &str,
    operator: &str,
    detail: String,
    est: u64,
    rows: &mut Vec<Tuple>,
) -> Result<()> {
    let current = *step;
    *step = step.checked_add(1).ok_or_else(|| internal("step"))?;
    rows.push(Tuple::new(vec![
        Value::Int(current),
        Value::Text(kind.to_owned()),
        Value::Text(operator.to_owned()),
        Value::Text(detail),
        Value::Int(i64::try_from(est).unwrap_or(i64::MAX)),
    ]));
    Ok(())
}

fn logical_est(op: &Op, catalog: &PhysCatalog) -> u64 {
    match &op.kind {
        OpKind::Get { rel } => catalog
            .rels
            .get(rel)
            .map(|rel| rel.cardinality)
            .unwrap_or(0),
        OpKind::Literal { rows } => u64::try_from(rows.len()).unwrap_or(u64::MAX),
        OpKind::Dee => 1,
        OpKind::Dum => 0,
        OpKind::Let { body, .. } | OpKind::Rename { input: body } => logical_est(body, catalog),
        OpKind::WithRef { .. } => 0,
        OpKind::Project { input, .. } => {
            let card = logical_est(input, catalog);
            if needs_distinct(&op.keys) {
                cost::distinct(card)
            } else {
                card
            }
        }
        OpKind::Restrict { input, pred } => {
            let card = logical_est(input, catalog);
            cost::restrict(card, covers_unique(&input.keys, pred), contradiction(pred))
        }
        OpKind::Join { left, right, on } => {
            let left_est = logical_est(left, catalog);
            let right_est = logical_est(right, catalog);
            if on.is_empty() {
                cost::product(left_est, right_est)
            } else {
                let left_shared: BTreeSet<u16> = on.iter().map(|(ord, _)| *ord).collect();
                let right_shared: BTreeSet<u16> = on.iter().map(|(_, ord)| *ord).collect();
                cost::join(
                    left_est,
                    right_est,
                    key_covered(&left.keys, &left_shared),
                    key_covered(&right.keys, &right_shared),
                )
            }
        }
        OpKind::Times { left, right } => {
            cost::product(logical_est(left, catalog), logical_est(right, catalog))
        }
        OpKind::Union(left, right) => {
            logical_est(left, catalog).saturating_add(logical_est(right, catalog))
        }
        OpKind::Minus(left, _)
        | OpKind::Matching { left, .. }
        | OpKind::NotMatching { left, .. } => logical_est(left, catalog),
        OpKind::Intersect(left, right) => {
            logical_est(left, catalog).min(logical_est(right, catalog))
        }
        OpKind::Extend { input, .. }
        | OpKind::Group { input, .. }
        | OpKind::TClose { input, .. }
        | OpKind::Ungroup { input, .. }
        | OpKind::Wrap { input, .. }
        | OpKind::Unwrap { input, .. } => logical_est(input, catalog),
        OpKind::Top {
            input, from, to, ..
        } => estimate_top(logical_est(input, catalog), from, to),
        OpKind::Summarize { input, group, .. } => {
            let card = logical_est(input, catalog);
            if group.is_empty() {
                1
            } else if card == 0 {
                0
            } else {
                (card / 2).max(1)
            }
        }
        OpKind::DeltaInsert { input, .. }
        | OpKind::DeltaUnion { input, .. }
        | OpKind::DeltaMinus { input, .. }
        | OpKind::Replace { input, .. } => logical_est(input, catalog),
        OpKind::DeltaDelete { .. } | OpKind::DeltaUpdate { .. } | OpKind::MultiWrite { .. } => 0,
    }
}

fn logical_children(op: &Op) -> Vec<&Op> {
    match &op.kind {
        OpKind::Let { value, body } => vec![value, body],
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
        | OpKind::Replace { input, .. } => vec![input],
        OpKind::Join { left, right, .. }
        | OpKind::Times { left, right }
        | OpKind::Matching { left, right, .. }
        | OpKind::NotMatching { left, right, .. } => vec![left, right],
        OpKind::Union(left, right)
        | OpKind::Minus(left, right)
        | OpKind::Intersect(left, right) => {
            vec![left, right]
        }
        OpKind::MultiWrite { arms } => arms.iter().collect(),
        OpKind::Get { .. }
        | OpKind::Literal { .. }
        | OpKind::Dee
        | OpKind::Dum
        | OpKind::WithRef { .. }
        | OpKind::DeltaDelete { .. }
        | OpKind::DeltaUpdate { .. } => Vec::new(),
    }
}

fn logical_name(kind: &OpKind) -> &'static str {
    match kind {
        OpKind::Get { .. } => "Get",
        OpKind::Literal { .. } => "Literal",
        OpKind::Dee => "Dee",
        OpKind::Dum => "Dum",
        OpKind::Let { .. } => "Let",
        OpKind::WithRef { .. } => "WithRef",
        OpKind::Project { .. } => "Project",
        OpKind::Restrict { .. } => "Restrict",
        OpKind::Rename { .. } => "Rename",
        OpKind::Join { .. } => "Join",
        OpKind::Times { .. } => "Times",
        OpKind::Union(_, _) => "Union",
        OpKind::Minus(_, _) => "Minus",
        OpKind::Intersect(_, _) => "Intersect",
        OpKind::Matching { .. } => "Matching",
        OpKind::NotMatching { .. } => "NotMatching",
        OpKind::Extend { .. } => "Extend",
        OpKind::Summarize { .. } => "Summarize",
        OpKind::Group { .. } => "Group",
        OpKind::TClose { .. } => "TClose",
        OpKind::Ungroup { .. } => "Ungroup",
        OpKind::Wrap { .. } => "Wrap",
        OpKind::Unwrap { .. } => "Unwrap",
        OpKind::Top { .. } => "Top",
        OpKind::DeltaInsert { .. } => "DeltaInsert",
        OpKind::DeltaUnion { .. } => "DeltaUnion",
        OpKind::DeltaMinus { .. } => "DeltaMinus",
        OpKind::DeltaDelete { .. } => "DeltaDelete",
        OpKind::DeltaUpdate { .. } => "DeltaUpdate",
        OpKind::Replace { .. } => "Replace",
        OpKind::MultiWrite { .. } => "MultiWrite",
    }
}

fn logical_detail(op: &Op) -> String {
    match &op.kind {
        OpKind::Get { rel }
        | OpKind::DeltaInsert { rel, .. }
        | OpKind::DeltaUnion { rel, .. }
        | OpKind::DeltaMinus { rel, .. }
        | OpKind::DeltaDelete { rel, .. }
        | OpKind::DeltaUpdate { rel, .. }
        | OpKind::Replace { rel, .. } => format!("rel {}", rel.0),
        OpKind::WithRef { slot } => format!("slot {slot}"),
        _ => String::new(),
    }
}

fn children(op: &PhysOp) -> Vec<&PhysOp> {
    match &op.kind {
        PhysKind::Filter { input, .. }
        | PhysKind::Project { input, .. }
        | PhysKind::HashDistinct { input }
        | PhysKind::Extend { input, .. }
        | PhysKind::HashAggregate { input, .. }
        | PhysKind::StreamAggregate { input, .. }
        | PhysKind::Sort { input, .. }
        | PhysKind::Group { input, .. }
        | PhysKind::TClose { input, .. }
        | PhysKind::Ungroup { input, .. }
        | PhysKind::Wrap { input, .. }
        | PhysKind::Unwrap { input, .. }
        | PhysKind::Top { input, .. }
        | PhysKind::DeltaInsert { input, .. }
        | PhysKind::DeltaUnion { input, .. }
        | PhysKind::DeltaMinus { input, .. }
        | PhysKind::DeltaDelete { input, .. }
        | PhysKind::DeltaUpdate { input, .. }
        | PhysKind::Replace { input, .. }
        | PhysKind::IndexNestedLoop { outer: input, .. }
        | PhysKind::IndexSemi { outer: input, .. }
        | PhysKind::IndexAnti { outer: input, .. } => vec![input],
        PhysKind::HashJoin { build, probe, .. } => vec![build, probe],
        PhysKind::MergeJoin { left, right, .. }
        | PhysKind::NestedLoop { left, right }
        | PhysKind::HashUnion { left, right }
        | PhysKind::HashMinus { left, right }
        | PhysKind::HashIntersect { left, right } => vec![left, right],
        PhysKind::DistinctProbe { outer, .. } | PhysKind::DistinctUnion { kept: outer, .. } => {
            vec![outer]
        }
        PhysKind::HashSemi { outer, inner, .. } | PhysKind::HashAnti { outer, inner, .. } => {
            vec![outer, inner]
        }
        PhysKind::Materialize { input, body, .. } => vec![input, body],
        PhysKind::MultiWrite { arms } => arms.iter().collect(),
        PhysKind::IndexScan { .. }
        | PhysKind::IndexLookup { .. }
        | PhysKind::DistinctScan { .. }
        | PhysKind::DistinctCount { .. }
        | PhysKind::Literal { .. }
        | PhysKind::Empty
        | PhysKind::WithRead { .. } => Vec::new(),
    }
}

fn kind_name(kind: &PhysKind) -> &'static str {
    match kind {
        PhysKind::IndexScan { .. } => "IndexScan",
        PhysKind::IndexLookup { .. } => "IndexLookup",
        PhysKind::Filter { .. } => "Filter",
        PhysKind::Project { .. } => "Project",
        PhysKind::HashDistinct { .. } => "HashDistinct",
        PhysKind::Extend { .. } => "Extend",
        PhysKind::HashJoin { .. } => "HashJoin",
        PhysKind::MergeJoin { .. } => "MergeJoin",
        PhysKind::IndexNestedLoop { .. } => "IndexNestedLoop",
        PhysKind::NestedLoop { .. } => "NestedLoop",
        PhysKind::HashSemi { .. } => "HashSemi",
        PhysKind::HashAnti { .. } => "HashAnti",
        PhysKind::IndexSemi { .. } => "IndexSemi",
        PhysKind::IndexAnti { .. } => "IndexAnti",
        PhysKind::HashUnion { .. } => "HashUnion",
        PhysKind::HashMinus { .. } => "HashMinus",
        PhysKind::HashIntersect { .. } => "HashIntersect",
        PhysKind::DistinctScan { .. } => "DistinctScan",
        PhysKind::DistinctCount { .. } => "DistinctCount",
        PhysKind::DistinctProbe { .. } => "DistinctProbe",
        PhysKind::DistinctUnion { .. } => "DistinctUnion",
        PhysKind::HashAggregate { .. } => "HashAggregate",
        PhysKind::StreamAggregate { .. } => "StreamAggregate",
        PhysKind::Sort { .. } => "Sort",
        PhysKind::Materialize { .. } => "Materialize",
        PhysKind::Group { .. } => "Group",
        PhysKind::TClose { .. } => "TClose",
        PhysKind::Ungroup { .. } => "Ungroup",
        PhysKind::Wrap { .. } => "Wrap",
        PhysKind::Unwrap { .. } => "Unwrap",
        PhysKind::Top { .. } => "Top",
        PhysKind::Literal { .. } => "Literal",
        PhysKind::Empty => "Empty",
        PhysKind::DeltaInsert { .. } => "DeltaInsert",
        PhysKind::DeltaUnion { .. } => "DeltaUnion",
        PhysKind::DeltaMinus { .. } => "DeltaMinus",
        PhysKind::DeltaDelete { .. } => "DeltaDelete",
        PhysKind::DeltaUpdate { .. } => "DeltaUpdate",
        PhysKind::Replace { .. } => "Replace",
        PhysKind::MultiWrite { .. } => "MultiWrite",
        PhysKind::WithRead { .. } => "WithRead",
    }
}

fn detail(op: &PhysOp) -> String {
    match &op.kind {
        PhysKind::IndexScan {
            rel,
            index,
            start,
            start_inclusive,
            end,
            end_inclusive,
            stop,
        } => format!(
            "rel {} index {index} start {} incl {start_inclusive} end {} incl {end_inclusive}{}",
            rel.0,
            start.len(),
            end.len(),
            if stop.is_some() { " stop" } else { "" }
        ),
        PhysKind::IndexLookup {
            rel,
            index,
            key,
            cost,
        } => format!("rel {} index {index} keys {} cost {cost}", rel.0, key.len()),
        PhysKind::Filter { pred, .. } => format!("pred {}", bool_name(pred)),
        PhysKind::Project {
            keep,
            need_distinct,
            ..
        } => format!("keep {} distinct {need_distinct}", keep.len()),
        PhysKind::HashDistinct { .. } => String::new(),
        PhysKind::Extend { items, .. } => format!("items {}", items.len()),
        PhysKind::HashJoin {
            on, build_is_left, ..
        } => format!(
            "build {} on {}",
            if *build_is_left { "left" } else { "right" },
            on.len()
        ),
        PhysKind::MergeJoin { on, .. } => format!("on {}", on.len()),
        PhysKind::IndexNestedLoop {
            outer_is_left,
            rel,
            index,
            key,
            inner_attrs,
            lookup,
            ..
        } => format!(
            "rel {} index {index} outer_left {outer_is_left} lookup {lookup} inners {} keys {}",
            rel.0,
            inner_attrs.len(),
            key.len()
        ),
        PhysKind::NestedLoop { .. } => format!("product {}", op.est_rows),
        PhysKind::HashSemi { on, .. } | PhysKind::HashAnti { on, .. } => format!("on {}", on.len()),
        PhysKind::IndexSemi {
            rel,
            index,
            key,
            inner_attrs,
            lookup,
            ..
        }
        | PhysKind::IndexAnti {
            rel,
            index,
            key,
            inner_attrs,
            lookup,
            ..
        } => format!(
            "rel {} index {index} lookup {lookup} inners {} keys {}",
            rel.0,
            inner_attrs.len(),
            key.len()
        ),
        PhysKind::HashUnion { .. }
        | PhysKind::HashMinus { .. }
        | PhysKind::HashIntersect { .. } => String::new(),
        PhysKind::DistinctScan { rel, index, .. } | PhysKind::DistinctUnion { rel, index, .. } => {
            format!("rel {} index {index}", rel.0)
        }
        PhysKind::DistinctCount {
            rel,
            index,
            from,
            aggs,
        } => format!(
            "rel {} index {index} group {} aggs {aggs}",
            rel.0,
            from.len()
        ),
        PhysKind::DistinctProbe {
            rel,
            index,
            emit_when_present,
            ..
        } => format!("rel {} index {index} present {emit_when_present}", rel.0),
        PhysKind::HashAggregate { group, aggs, .. }
        | PhysKind::StreamAggregate { group, aggs, .. } => {
            format!("group {} aggs {}", group.len(), aggs.len())
        }
        PhysKind::Sort { keys, .. } => format!("keys {}", keys.len()),
        PhysKind::Materialize { slot, .. } => format!("slot {slot}"),
        PhysKind::Group { cols, .. } | PhysKind::Wrap { cols, .. } => {
            format!("cols {}", cols.len())
        }
        PhysKind::TClose { from, to, .. } => format!("from {from} to {to}"),
        PhysKind::Top {
            by, ordered, ord, ..
        } => {
            let names = by
                .iter()
                .map(|ordinal| {
                    op.heading
                        .attrs()
                        .iter()
                        .find(|attr| attr.ordinal == *ordinal)
                        .map(|attr| attr.name.as_str())
                        .unwrap_or("?")
                })
                .collect::<Vec<_>>()
                .join(",");
            let position = match ord {
                Some(ordinal) => ordinal.to_string(),
                None => "-".to_owned(),
            };
            format!("by {names} ord {position} ordered {ordered}")
        }
        PhysKind::Ungroup { attr, .. } | PhysKind::Unwrap { attr, .. } => format!("attr {attr}"),
        PhysKind::Literal { rows } => format!("rows {}", rows.len()),
        PhysKind::Empty => String::new(),
        PhysKind::DeltaInsert { rel, .. }
        | PhysKind::DeltaUnion { rel, .. }
        | PhysKind::DeltaMinus { rel, .. }
        | PhysKind::DeltaDelete { rel, .. }
        | PhysKind::DeltaUpdate { rel, .. }
        | PhysKind::Replace { rel, .. } => format!("rel {}", rel.0),
        PhysKind::MultiWrite { arms } => format!("arms {}", arms.len()),
        PhysKind::WithRead { slot } => format!("slot {slot}"),
    }
}

fn bool_name(pred: &BoundBool) -> &'static str {
    match pred {
        BoundBool::Lit(_) => "lit",
        BoundBool::Not(_) => "not",
        BoundBool::And(_, _) => "and",
        BoundBool::Or(_, _) => "or",
        BoundBool::Cmp(_, _, _) => "cmp",
        BoundBool::RelCmp(_, _, _) => "rel",
        BoundBool::Exists(_) => "exists",
        BoundBool::StartsWith(_, _) => "prefix",
        BoundBool::Is { .. } => "is",
        BoundBool::Case { .. } => "case",
    }
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::AggFunc;
    use crate::logical::BoundAgg;

    fn names(cols: &[&str]) -> Heading {
        Heading::try_new(
            cols.iter()
                .map(|name| {
                    (
                        Ident::new(*name).expect(name),
                        TypeRef::named(Ident::builtin("Int")),
                    )
                })
                .collect(),
        )
        .expect("heading")
    }

    fn lit(value: i64) -> BoundScalar {
        BoundScalar::Lit(Value::Int(value))
    }

    fn param(slot: u32) -> BoundScalar {
        BoundScalar::Param(slot)
    }

    fn cmp(ordinal: u16, op: CmpOp, scalar: BoundScalar) -> BoundBool {
        BoundBool::Cmp(BoundScalar::Attr(AttrRef { input: 0, ordinal }), op, scalar)
    }

    fn eq(ordinal: u16, scalar: BoundScalar) -> BoundBool {
        cmp(ordinal, CmpOp::Eq, scalar)
    }

    fn and(left: BoundBool, right: BoundBool) -> BoundBool {
        BoundBool::And(Box::new(left), Box::new(right))
    }

    fn leaf(heading: Heading, keys: Option<Vec<Vec<u16>>>, kind: OpKind) -> Op {
        Op {
            heading,
            keys,
            kind,
        }
    }

    fn get(id: u32, cols: &[&str], keys: &[&[u16]]) -> Op {
        leaf(
            names(cols),
            Some(keys.iter().map(|key| key.to_vec()).collect()),
            OpKind::Get { rel: RelId(id) },
        )
    }

    fn index(id: u32, attrs: &[u16], unique: bool, clustered: bool, height: u32) -> IndexStat {
        IndexStat {
            id,
            attrs: attrs.to_vec(),
            unique,
            clustered,
            sort: false,
            distinct: false,
            groups: 0,
            height,
            overflow: 0,
        }
    }

    fn stats(rows: &[(u32, u64, Vec<IndexStat>)]) -> PhysCatalog {
        let mut catalog = PhysCatalog::new();
        for (id, card, indexes) in rows {
            catalog.insert(
                RelId(*id),
                RelStat {
                    cardinality: *card,
                    indexes: indexes.clone(),
                },
            );
        }
        catalog
    }

    fn primary(id: u32, card: u64, height: u32) -> (u32, u64, Vec<IndexStat>) {
        (id, card, vec![index(0, &[0], true, true, height)])
    }

    fn planned(op: &Op, catalog: &PhysCatalog) -> PhysOp {
        plan(op, catalog).expect("plan")
    }

    fn has_sort(op: &PhysOp) -> bool {
        matches!(op.kind, PhysKind::Sort { .. }) || children(op).into_iter().any(has_sort)
    }

    #[test]
    fn primary_key_equality_is_a_lookup_and_a_parameter_stays_bound() {
        let catalog = stats(&[primary(1, 100, 1)]);
        let op = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(get(1, &["a", "b"], &[&[0]])),
                pred: eq(0, param(0)),
            },
        );
        let plan = planned(&op, &catalog);
        match &plan.kind {
            PhysKind::IndexLookup {
                key, cost, index, ..
            } => {
                assert_eq!(*index, 0);
                assert_eq!(key, &vec![param(0)]);
                assert_eq!(*cost, 1);
            }
            other => panic!("lookup, got {}", kind_name(other)),
        }
        assert_eq!(plan.est_rows, 1);

        let selected = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(get(1, &["a", "b"], &[&[0]])),
                pred: eq(
                    0,
                    BoundScalar::Selector {
                        type_id: 1,
                        arg: Box::new(lit(1)),
                    },
                ),
            },
        );
        let plan = planned(&selected, &catalog);
        match &plan.kind {
            PhysKind::IndexLookup { key, .. } => {
                assert!(matches!(key.as_slice(), [BoundScalar::Selector { .. }]));
            }
            other => panic!("selector lookup, got {}", kind_name(other)),
        }

        let ranged = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(get(1, &["a", "b"], &[&[0]])),
                pred: cmp(0, CmpOp::Gt, lit(1)),
            },
        );
        let plan = planned(&ranged, &catalog);
        match &plan.kind {
            PhysKind::IndexScan {
                start,
                start_inclusive,
                end,
                ..
            } => {
                assert_eq!(start, &vec![lit(1)]);
                assert!(!start_inclusive);
                assert!(end.is_empty());
            }
            other => panic!("scan, got {}", kind_name(other)),
        }
        assert_eq!(plan.est_rows, 10);
    }

    #[test]
    fn residual_or_and_not_stay_a_filter_over_a_scan() {
        let catalog = stats(&[primary(1, 100, 1)]);
        let base = get(1, &["a", "b"], &[&[0]]);
        let residual = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(base.clone()),
                pred: and(eq(0, lit(1)), eq(1, lit(2))),
            },
        );
        let plan = planned(&residual, &catalog);
        match &plan.kind {
            PhysKind::Filter { input, pred, .. } => {
                assert!(matches!(input.kind, PhysKind::IndexLookup { .. }));
                assert!(matches!(
                    pred,
                    BoundBool::Cmp(BoundScalar::Attr(attr), CmpOp::Eq, _) if attr.ordinal == 1
                ));
            }
            other => panic!("filter, got {}", kind_name(other)),
        }

        let either = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(base.clone()),
                pred: BoundBool::Or(Box::new(eq(0, lit(1))), Box::new(eq(0, lit(2)))),
            },
        );
        let plan = planned(&either, &catalog);
        match &plan.kind {
            PhysKind::Filter { input, .. } => match &input.kind {
                PhysKind::IndexScan { start, end, .. } => {
                    assert!(start.is_empty());
                    assert!(end.is_empty());
                }
                other => panic!("scan, got {}", kind_name(other)),
            },
            other => panic!("filter, got {}", kind_name(other)),
        }
        assert_eq!(plan.order, Order::Keys(vec![0]));

        let negated = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(base),
                pred: BoundBool::Not(Box::new(eq(0, lit(1)))),
            },
        );
        let plan = planned(&negated, &catalog);
        assert!(matches!(
            plan.kind,
            PhysKind::Filter {
                input: ref child,
                ..
            } if matches!(child.kind, PhysKind::IndexScan { .. })
        ));
    }

    #[test]
    fn a_literal_prefix_is_an_index_range() {
        let catalog = stats(&[primary(1, 100, 1)]);
        let base = get(1, &["a", "b"], &[&[0]]);
        let prefixed = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(base.clone()),
                pred: BoundBool::StartsWith(
                    BoundScalar::Attr(AttrRef {
                        input: 0,
                        ordinal: 0,
                    }),
                    BoundScalar::Lit(Value::Text("ab".into())),
                ),
            },
        );
        let plan = planned(&prefixed, &catalog);
        match &plan.kind {
            PhysKind::IndexScan {
                start,
                start_inclusive,
                end,
                end_inclusive,
                ..
            } => {
                assert_eq!(start, &vec![BoundScalar::Lit(Value::Text("ab".into()))]);
                assert!(*start_inclusive);
                assert_eq!(end, &vec![BoundScalar::Lit(Value::Bytes(b"ac".to_vec()))]);
                assert!(!*end_inclusive);
            }
            other => panic!("prefix scan, got {}", kind_name(other)),
        }

        let edged = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(base.clone()),
                pred: BoundBool::StartsWith(
                    BoundScalar::Attr(AttrRef {
                        input: 0,
                        ordinal: 0,
                    }),
                    BoundScalar::Lit(Value::Bytes(vec![0x61, 0xFF])),
                ),
            },
        );
        let plan = planned(&edged, &catalog);
        match &plan.kind {
            PhysKind::IndexScan { end, .. } => {
                assert_eq!(end, &vec![BoundScalar::Lit(Value::Bytes(vec![0x62]))]);
            }
            other => panic!("edge scan, got {}", kind_name(other)),
        }

        let open = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(base.clone()),
                pred: BoundBool::StartsWith(
                    BoundScalar::Attr(AttrRef {
                        input: 0,
                        ordinal: 0,
                    }),
                    BoundScalar::Lit(Value::Bytes(vec![0xFF])),
                ),
            },
        );
        let plan = planned(&open, &catalog);
        match &plan.kind {
            PhysKind::Filter { input, pred, .. } => {
                assert!(matches!(pred, BoundBool::StartsWith(_, _)));
                match &input.kind {
                    PhysKind::IndexScan {
                        start,
                        start_inclusive,
                        end,
                        ..
                    } => {
                        assert_eq!(start, &vec![BoundScalar::Lit(Value::Bytes(vec![0xFF]))]);
                        assert!(*start_inclusive);
                        assert!(end.is_empty());
                    }
                    other => panic!("open scan, got {}", kind_name(other)),
                }
            }
            other => panic!("open filter, got {}", kind_name(other)),
        }

        let parameter = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(base),
                pred: BoundBool::StartsWith(
                    BoundScalar::Attr(AttrRef {
                        input: 0,
                        ordinal: 0,
                    }),
                    param(0),
                ),
            },
        );
        let plan = planned(&parameter, &catalog);
        match &plan.kind {
            PhysKind::Filter { input, .. } => match &input.kind {
                PhysKind::IndexScan { start, end, .. } => {
                    assert!(start.is_empty());
                    assert!(end.is_empty());
                }
                other => panic!("param scan, got {}", kind_name(other)),
            },
            other => panic!("param filter, got {}", kind_name(other)),
        }
    }

    #[test]
    fn the_longest_unique_index_wins_and_a_non_unique_equality_scans() {
        let mut indexes = vec![index(0, &[0], true, true, 1)];
        indexes.push(IndexStat {
            id: 1,
            attrs: vec![1, 0],
            unique: true,
            clustered: false,
            sort: false,
            distinct: false,
            groups: 0,
            height: 2,
            overflow: 3,
        });
        let catalog = stats(&[(1, 80, indexes)]);
        let both = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(get(1, &["a", "b"], &[&[0]])),
                pred: and(eq(0, lit(1)), eq(1, lit(2))),
            },
        );
        let plan = planned(&both, &catalog);
        match &plan.kind {
            PhysKind::IndexLookup {
                index, key, cost, ..
            } => {
                assert_eq!(*index, 1);
                assert_eq!(key, &vec![lit(2), lit(1)]);
                assert_eq!(*cost, 5);
            }
            other => panic!("lookup, got {}", kind_name(other)),
        }

        let catalog = stats(&[(1, 50, vec![index(0, &[0], false, true, 1)])]);
        let op = leaf(
            names(&["a"]),
            Some(vec![vec![]]),
            OpKind::Restrict {
                input: Box::new(get(1, &["a"], &[])),
                pred: eq(0, lit(4)),
            },
        );
        let plan = planned(&op, &catalog);
        assert!(matches!(
            plan.kind,
            PhysKind::IndexScan {
                start_inclusive: true,
                end_inclusive: true,
                ..
            }
        ));
        assert_eq!(plan.est_rows, 5);
    }

    #[test]
    fn a_sort_index_feeds_a_stream_aggregate_and_a_merge_join() {
        let mut indexes = vec![index(0, &[1], true, true, 1)];
        indexes.push(IndexStat {
            id: 2,
            attrs: vec![0],
            unique: false,
            clustered: false,
            sort: true,
            distinct: false,
            groups: 0,
            height: 1,
            overflow: 0,
        });
        let catalog = stats(&[(1, 40, indexes.clone()), (2, 40, indexes)]);
        let summarized = leaf(
            names(&["k", "n"]),
            None,
            OpKind::Summarize {
                input: Box::new(get(1, &["k", "v"], &[&[1]])),
                group: vec![0],
                aggs: vec![BoundAgg {
                    func: AggFunc::Count,
                    arg: None,
                }],
            },
        );
        let plan = planned(&summarized, &catalog);
        match &plan.kind {
            PhysKind::StreamAggregate { input, .. } => match &input.kind {
                PhysKind::IndexScan { index, .. } => assert_eq!(*index, 2),
                other => panic!("scan, got {}", kind_name(other)),
            },
            other => panic!("aggregate, got {}", kind_name(other)),
        }

        let plain = stats(&[(
            1,
            40,
            vec![
                index(0, &[1], true, true, 1),
                index(2, &[0], false, false, 1),
            ],
        )]);
        let plan = planned(&summarized, &plain);
        assert!(matches!(plan.kind, PhysKind::HashAggregate { .. }));

        let joined = leaf(
            names(&["k", "v", "n"]),
            None,
            OpKind::Join {
                left: Box::new(get(1, &["k", "v"], &[&[1]])),
                right: Box::new(get(2, &["k", "n"], &[&[1]])),
                on: vec![(0, 0)],
            },
        );
        let plan = planned(&joined, &catalog);
        assert!(matches!(plan.kind, PhysKind::MergeJoin { .. }));
        assert_eq!(plan.order, Order::Keys(vec![0]));
    }

    #[test]
    fn merge_requires_order_and_hash_builds_the_smaller_side() {
        let catalog = stats(&[primary(1, 10, 1), primary(2, 10, 1)]);
        let joined = leaf(
            names(&["a", "b", "c"]),
            Some(vec![vec![0]]),
            OpKind::Join {
                left: Box::new(get(1, &["a", "b"], &[&[0]])),
                right: Box::new(get(2, &["a", "c"], &[&[0]])),
                on: vec![(0, 0)],
            },
        );
        let plan = planned(&joined, &catalog);
        assert!(matches!(plan.kind, PhysKind::MergeJoin { .. }));
        assert_eq!(plan.order, Order::Keys(vec![0]));
        assert_eq!(plan.est_rows, 10);
        assert!(!has_sort(&plan));

        // Join on b. The scans are ordered on a, so neither merge nor an index prefix applies.
        let right = get(2, &["b", "a"], &[&[1]]);
        let catalog = stats(&[
            (1, 10, vec![index(0, &[0], true, true, 1)]),
            (2, 100, vec![index(0, &[1], true, true, 1)]),
        ]);
        let off_key = leaf(
            names(&["a", "b"]),
            None,
            OpKind::Join {
                left: Box::new(get(1, &["a", "b"], &[&[0]])),
                right: Box::new(right),
                on: vec![(1, 0)],
            },
        );
        let plan = planned(&off_key, &catalog);
        match &plan.kind {
            PhysKind::HashJoin {
                build_is_left,
                build,
                ..
            } => {
                assert!(*build_is_left);
                assert_eq!(build.est_rows, 10);
            }
            other => panic!("hash, got {}", kind_name(other)),
        }
        assert_eq!(plan.order, Order::None);
        assert!(!has_sort(&plan));
        assert_eq!(plan.est_rows, 100);
    }

    #[test]
    fn index_nested_loop_wins_when_it_is_strictly_cheaper() {
        let catalog = stats(&[primary(1, 10, 0), primary(2, 100, 0)]);
        let joined = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::Join {
                left: Box::new(get(1, &["a"], &[&[0]])),
                right: Box::new(get(2, &["a", "b"], &[&[0]])),
                on: vec![(0, 0)],
            },
        );
        let plan = planned(&joined, &catalog);
        match &plan.kind {
            PhysKind::IndexNestedLoop {
                outer_is_left,
                lookup,
                key,
                ..
            } => {
                assert!(*outer_is_left);
                assert!(*lookup);
                assert_eq!(
                    key,
                    &vec![BoundScalar::Attr(AttrRef {
                        input: 0,
                        ordinal: 0
                    })]
                );
            }
            other => panic!("inl, got {}", kind_name(other)),
        }
        assert_eq!(plan.est_rows, 10);
    }

    #[test]
    fn nested_loop_covers_times_and_a_disjoint_join_at_every_size() {
        let catalog = stats(&[primary(1, 1, 0), primary(2, 1, 0)]);
        let times = leaf(
            names(&["a", "b"]),
            None,
            OpKind::Times {
                left: Box::new(get(1, &["a"], &[&[0]])),
                right: Box::new(get(2, &["b"], &[&[0]])),
            },
        );
        let plan = planned(&times, &catalog);
        assert!(matches!(plan.kind, PhysKind::NestedLoop { .. }));
        assert_eq!(plan.est_rows, 1);

        let catalog = stats(&[primary(1, 2, 0), primary(2, 3, 0)]);
        let disjoint = leaf(
            names(&["a", "b"]),
            None,
            OpKind::Join {
                left: Box::new(get(1, &["a"], &[&[0]])),
                right: Box::new(get(2, &["b"], &[&[0]])),
                on: Vec::new(),
            },
        );
        let plan = planned(&disjoint, &catalog);
        assert!(matches!(plan.kind, PhysKind::NestedLoop { .. }));
        assert_eq!(plan.est_rows, 6);
    }

    #[test]
    fn semi_uses_an_index_probe_only_when_that_costs_less_than_hash() {
        let catalog = stats(&[primary(1, 10, 0), primary(2, 40, 0)]);
        let matched = leaf(
            names(&["a"]),
            Some(vec![vec![0]]),
            OpKind::Matching {
                left: Box::new(get(1, &["a"], &[&[0]])),
                right: Box::new(get(2, &["a"], &[&[0]])),
                on: vec![(0, 0)],
            },
        );
        let plan = planned(&matched, &catalog);
        assert!(matches!(
            plan.kind,
            PhysKind::IndexSemi { lookup: true, .. }
        ));
        assert_eq!(plan.order, Order::Keys(vec![0]));

        let catalog = stats(&[
            (1, 10, vec![index(0, &[0], true, true, 4)]),
            primary(2, 10, 4),
        ]);
        let missed = leaf(
            names(&["a", "b"]),
            Some(vec![vec![0]]),
            OpKind::NotMatching {
                left: Box::new(get(1, &["a", "b"], &[&[0]])),
                right: Box::new(get(2, &["b"], &[&[0]])),
                on: vec![(1, 0)],
            },
        );
        let plan = planned(&missed, &catalog);
        assert!(matches!(plan.kind, PhysKind::HashAnti { .. }));
    }

    #[test]
    fn stream_aggregate_needs_the_group_order_and_does_not_sort() {
        let catalog = stats(&[primary(1, 20, 1)]);
        let grouped = leaf(
            names(&["a", "n"]),
            Some(vec![vec![0]]),
            OpKind::Summarize {
                input: Box::new(get(1, &["a", "b"], &[&[0]])),
                group: vec![0],
                aggs: vec![BoundAgg {
                    func: AggFunc::Count,
                    arg: None,
                }],
            },
        );
        let plan = planned(&grouped, &catalog);
        assert!(matches!(plan.kind, PhysKind::StreamAggregate { .. }));
        assert_eq!(plan.order, Order::Keys(vec![0]));
        assert!(!has_sort(&plan));

        let hashed = leaf(
            names(&["b", "n"]),
            Some(vec![vec![0]]),
            OpKind::Summarize {
                input: Box::new(get(1, &["a", "b"], &[&[0]])),
                group: vec![1],
                aggs: vec![BoundAgg {
                    func: AggFunc::Count,
                    arg: None,
                }],
            },
        );
        let plan = planned(&hashed, &catalog);
        assert!(matches!(plan.kind, PhysKind::HashAggregate { .. }));
        assert_eq!(plan.order, Order::None);
        assert!(!has_sort(&plan));
    }

    #[test]
    fn project_distinct_follows_the_keys_and_rename_disappears() {
        let catalog = stats(&[primary(1, 100, 1)]);
        let kept = leaf(
            names(&["a"]),
            Some(vec![vec![0]]),
            OpKind::Project {
                input: Box::new(get(1, &["a", "b"], &[&[0]])),
                keep: vec![0],
            },
        );
        let plan = planned(&kept, &catalog);
        match &plan.kind {
            PhysKind::Project { need_distinct, .. } => assert!(!need_distinct),
            other => panic!("project, got {}", kind_name(other)),
        }
        assert_eq!(plan.est_rows, 100);
        assert_eq!(plan.order, Order::Keys(vec![0]));

        let dropped = leaf(
            names(&["b"]),
            None,
            OpKind::Project {
                input: Box::new(get(1, &["a", "b"], &[&[0]])),
                keep: vec![1],
            },
        );
        let plan = planned(&dropped, &catalog);
        match &plan.kind {
            PhysKind::Project { need_distinct, .. } => assert!(*need_distinct),
            other => panic!("project, got {}", kind_name(other)),
        }
        assert_eq!(plan.est_rows, 50);
        assert_eq!(plan.order, Order::None);

        let empty_key = leaf(
            names(&["a"]),
            Some(vec![vec![]]),
            OpKind::Project {
                input: Box::new(get(1, &["a"], &[&[]])),
                keep: vec![0],
            },
        );
        let plan = planned(&empty_key, &catalog);
        assert!(matches!(
            plan.kind,
            PhysKind::Project {
                need_distinct: false,
                ..
            }
        ));

        let renamed = leaf(
            names(&["z", "b"]),
            Some(vec![vec![0]]),
            OpKind::Rename {
                input: Box::new(get(1, &["a", "b"], &[&[0]])),
            },
        );
        let plan = planned(&renamed, &catalog);
        assert!(matches!(plan.kind, PhysKind::IndexScan { .. }));
        assert_eq!(plan.heading.attrs()[0].name, Ident::new("z").expect("z"));
    }

    #[test]
    fn assignment_of_union_is_a_delta_over_hash_union() {
        let catalog = stats(&[primary(1, 4, 1)]);
        let scan = get(1, &["a"], &[&[0]]);
        let op = leaf(
            names(&["a"]),
            None,
            OpKind::DeltaUnion {
                rel: RelId(1),
                input: Box::new(leaf(
                    names(&["a"]),
                    None,
                    OpKind::Union(Box::new(scan.clone()), Box::new(scan)),
                )),
            },
        );
        let plan = planned(&op, &catalog);
        match &plan.kind {
            PhysKind::DeltaUnion { input, .. } => {
                assert!(matches!(input.kind, PhysKind::HashUnion { .. }));
            }
            other => panic!("delta, got {}", kind_name(other)),
        }

        let deleted = leaf(
            names(&["a"]),
            None,
            OpKind::DeltaDelete {
                rel: RelId(1),
                pred: eq(0, lit(1)),
            },
        );
        let plan = planned(&deleted, &catalog);
        match &plan.kind {
            PhysKind::DeltaDelete { input, .. } => {
                assert!(matches!(input.kind, PhysKind::IndexLookup { .. }));
            }
            other => panic!("delete, got {}", kind_name(other)),
        }
    }

    #[test]
    fn with_materializes_a_repeated_use_and_inlines_one_use() {
        let catalog = stats(&[primary(1, 3, 1)]);
        let value = get(1, &["a"], &[&[0]]);
        let repeated = leaf(
            names(&["a"]),
            None,
            OpKind::Let {
                value: Box::new(value.clone()),
                body: Box::new(leaf(
                    names(&["a"]),
                    None,
                    OpKind::Union(
                        Box::new(leaf(names(&["a"]), None, OpKind::WithRef { slot: 0 })),
                        Box::new(leaf(names(&["a"]), None, OpKind::WithRef { slot: 0 })),
                    ),
                )),
            },
        );
        let plan = planned(&repeated, &catalog);
        match &plan.kind {
            PhysKind::Materialize { input, body, slot } => {
                assert_eq!(*slot, 0);
                assert!(matches!(input.kind, PhysKind::IndexScan { .. }));
                assert!(matches!(body.kind, PhysKind::HashUnion { .. }));
            }
            other => panic!("materialize, got {}", kind_name(other)),
        }
        assert_eq!(plan.order, Order::None);

        let once = leaf(
            names(&["a"]),
            Some(vec![vec![0]]),
            OpKind::Let {
                value: Box::new(value),
                body: Box::new(leaf(
                    names(&["a"]),
                    Some(vec![vec![0]]),
                    OpKind::WithRef { slot: 0 },
                )),
            },
        );
        let plan = planned(&once, &catalog);
        assert!(matches!(plan.kind, PhysKind::IndexScan { .. }));
        assert_eq!(plan.order, Order::Keys(vec![0]));
    }

    #[test]
    fn explain_is_a_relation_and_execute_is_unsupported() {
        let catalog = stats(&[primary(1, 100, 1)]);
        let op = leaf(
            names(&["a"]),
            Some(vec![vec![0]]),
            OpKind::Restrict {
                input: Box::new(get(1, &["a"], &[&[0]])),
                pred: eq(0, lit(7)),
            },
        );
        let plan = planned(&op, &catalog);
        let explained = explain(&op, &plan, &catalog).expect("explain");
        assert_eq!(
            explained
                .heading()
                .attrs()
                .iter()
                .map(|attr| attr.name.as_str())
                .collect::<Vec<_>>(),
            vec!["step", "kind", "operator", "detail", "est_rows"]
        );
        let mut saw_lookup = false;
        let mut steps = BTreeSet::new();
        for tuple in explained.iter() {
            let values = tuple.values();
            let Value::Int(step) = values[0] else {
                panic!("step")
            };
            steps.insert(step);
            if values[1] == Value::Text("physical".into())
                && values[2] == Value::Text("IndexLookup".into())
            {
                saw_lookup = true;
                assert_eq!(values[4], Value::Int(1));
            }
        }
        assert!(saw_lookup);
        assert_eq!(steps.len(), explained.len());
        let err = execute(&plan).expect_err("execute");
        assert_eq!(err.kind, ErrorKind::Unsupported("execute"));
    }

    #[test]
    fn nested_value_operators_keep_their_names() {
        let catalog = stats(&[primary(1, 2, 0)]);
        let input = get(1, &["a", "b"], &[&[0]]);
        let grouped = leaf(
            names(&["a", "g"]),
            Some(vec![vec![0]]),
            OpKind::Group {
                input: Box::new(input.clone()),
                cols: vec![1],
            },
        );
        assert!(matches!(
            planned(&grouped, &catalog).kind,
            PhysKind::Group { .. }
        ));
        let wrapped = leaf(
            names(&["a", "t"]),
            Some(vec![vec![0]]),
            OpKind::Wrap {
                input: Box::new(input),
                cols: vec![1],
            },
        );
        assert!(matches!(
            planned(&wrapped, &catalog).kind,
            PhysKind::Wrap { .. }
        ));
    }

    #[test]
    fn every_physical_arm_can_be_built() {
        let heading = Heading::empty();
        let child = || Box::new(node(heading.clone(), Order::None, 0, PhysKind::Empty));
        let key = vec![BoundScalar::Lit(Value::Int(1))];
        let arms = [
            node(
                heading.clone(),
                Order::Keys(vec![0]),
                1,
                PhysKind::IndexScan {
                    rel: RelId(1),
                    index: 0,
                    start: Vec::new(),
                    start_inclusive: true,
                    end: Vec::new(),
                    end_inclusive: true,
                    stop: None,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::IndexLookup {
                    rel: RelId(1),
                    index: 0,
                    key: key.clone(),
                    cost: 1,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Filter {
                    input: child(),
                    pred: BoundBool::Lit(true),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Project {
                    input: child(),
                    keep: vec![0],
                    need_distinct: true,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::HashDistinct { input: child() },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Extend {
                    input: child(),
                    items: Vec::new(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::HashJoin {
                    build: child(),
                    probe: child(),
                    on: Vec::new(),
                    build_is_left: true,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::MergeJoin {
                    left: child(),
                    right: child(),
                    on: Vec::new(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::IndexNestedLoop {
                    outer: child(),
                    outer_is_left: true,
                    rel: RelId(1),
                    index: 0,
                    key: key.clone(),
                    inner_attrs: vec![0],
                    lookup: true,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::NestedLoop {
                    left: child(),
                    right: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::HashSemi {
                    outer: child(),
                    inner: child(),
                    on: Vec::new(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::HashAnti {
                    outer: child(),
                    inner: child(),
                    on: Vec::new(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::IndexSemi {
                    outer: child(),
                    rel: RelId(1),
                    index: 0,
                    key: key.clone(),
                    inner_attrs: vec![0],
                    lookup: true,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::IndexAnti {
                    outer: child(),
                    rel: RelId(1),
                    index: 0,
                    key: key.clone(),
                    inner_attrs: vec![0],
                    lookup: false,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::HashUnion {
                    left: child(),
                    right: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::HashMinus {
                    left: child(),
                    right: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::HashIntersect {
                    left: child(),
                    right: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::HashAggregate {
                    input: child(),
                    group: Vec::new(),
                    aggs: Vec::new(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::StreamAggregate {
                    input: child(),
                    group: Vec::new(),
                    aggs: Vec::new(),
                },
            ),
            node(
                heading.clone(),
                Order::Keys(vec![0]),
                1,
                PhysKind::Sort {
                    input: child(),
                    keys: vec![0],
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Materialize {
                    input: child(),
                    body: child(),
                    slot: 0,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Group {
                    input: child(),
                    cols: Vec::new(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::TClose {
                    input: child(),
                    from: 0,
                    to: 1,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Ungroup {
                    input: child(),
                    attr: 0,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Wrap {
                    input: child(),
                    cols: Vec::new(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Unwrap {
                    input: child(),
                    attr: 0,
                },
            ),
            node(
                heading.clone(),
                Order::Keys(vec![0]),
                1,
                PhysKind::Top {
                    input: child(),
                    from: BoundScalar::Lit(Value::Int(0)),
                    to: BoundScalar::Lit(Value::Int(1)),
                    by: vec![0],
                    ord: None,
                    ordered: true,
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Literal { rows: Vec::new() },
            ),
            node(heading.clone(), Order::Empty, 0, PhysKind::Empty),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::DeltaInsert {
                    rel: RelId(1),
                    input: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::DeltaUnion {
                    rel: RelId(1),
                    input: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::DeltaMinus {
                    rel: RelId(1),
                    input: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::DeltaDelete {
                    rel: RelId(1),
                    input: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::DeltaUpdate {
                    rel: RelId(1),
                    sets: Vec::new(),
                    input: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                1,
                PhysKind::Replace {
                    rel: RelId(1),
                    input: child(),
                },
            ),
            node(
                heading.clone(),
                Order::None,
                0,
                PhysKind::MultiWrite { arms: Vec::new() },
            ),
            node(
                heading.clone(),
                Order::None,
                0,
                PhysKind::WithRead { slot: 0 },
            ),
        ];
        assert_eq!(arms.len(), 37);
        assert!(
            arms.iter()
                .any(|op| matches!(op.kind, PhysKind::Sort { .. }))
        );
        assert!(arms.iter().any(|op| kind_name(&op.kind) == "HashDistinct"));
        let _ = detail(&arms[0]);
    }
}
