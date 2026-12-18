//! Streaming physical operators.
//!
//! `IndexScan`, `IndexLookup`, `Filter`, `Project`, `HashDistinct`, `Sort`,
//! join, semi, set operators, `Extend`, aggregates, `Group`, `Ungroup`, `Wrap`,
//! `Unwrap`, `WITH`, `Literal`, and `Empty` produce tuples. A writer reads every
//! input, then installs. Multiple assignment reads every arm before installing
//! any of them. Inclusion dependencies are checked after that install. A query
//! cursor that still contains a writer returns [`ErrorKind::Unsupported`]. A
//! stored tuple, a literal row, a join or set
//! output, an aggregate output, a group or ungroup output, or a `TCLOSE` pair
//! spends one unit of fuel. Extend, wrap, unwrap, sort, `TOP`, and a `WITH` read
//! do not spend it again. A `TCLOSE` spill re-read does not spend it again. An image tuple spends one unit when it is placed in the result. An
//! empty image spends none. `EXISTS` of an image spends one unit only when a
//! tuple is found. An ordered `TOP` stops its index scan after the requested
//! tuples, so the tail is not read and is not charged. A key bound seeks to the
//! start and stops at the end, so leaves outside that range are not read. An
//! index nested-loop probe seeks the same way. The heap path reads every input tuple
//! and keeps at most the end bound, up to `sort_memory`, without spilling.
//! Sort keeps encoded tuples up to `sort_memory`, then writes
//! `{db}-tmp-{pid}-{seq}` runs and merges them. Dropping the cursor unlinks
//! those runs. Hash tables count encoded bytes against `hash_memory`. Past that
//! cap they write the same kind of run, partitioned by a key byte, and read one
//! partition back. A single tuple may exceed the cap. A key that still does not
//! fit after its bytes are exhausted is `Limits(Memory)`. Fuel is charged when
//! a tuple is produced, not when a run is written. An empty extend does not
//! evaluate its items. A grand aggregate is one
//! row: `COUNT` is 0, and `SUM`, `MIN`, `MAX`, `AND`, and `OR` of that empty
//! group are arithmetic errors. An empty grouping key yields one tuple. An empty
//! relation-valued attribute disappears on ungroup. `WITH` evaluates its value
//! even when the body does not read it. `IS` is evaluated by [`Filter`]; it is
//! not an index bound.
//!
//! [`ErrorKind::Unsupported`]: crate::error::ErrorKind::Unsupported
//! [`Filter`]: crate::physical::PhysKind::Filter

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use crate::ast::{RelCmpOp, RelExpr, Statement, Write as AstWrite};
use crate::catalog::{
    catalog_rows, delete_key, distinct_mismatch, get_key, insert_tuple, layout_of, load_snapshot,
    probe_index, replace_relation, scan_rel, spell_type,
};
use crate::error::{ConstraintKind, Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_TUPLE_BYTES, MAX_VALUE_NESTING};
use crate::logical::{
    AttrRef, Bound, BoundAgg, BoundBool, BoundCaseBody, BoundKind, BoundScalar, CatalogSnapshot,
    RelId, RelKind, TypeEnv, bind_query, bind_query_infer, bind_writes, bind_writes_infer,
    decode_pred, lower, reads_stored_agg, reads_stored_bool, reads_stored_scalar, rewrite,
};
use crate::physical::{self, IndexStat, Order, PhysCatalog, PhysKind, PhysOp, RelStat};
use crate::storage::btree::{self, tuple_count};
use crate::storage::codec::{
    Layout, decode_tuple, decode_tuple_key, encode_tuple, encode_tuple_key,
};
use crate::storage::hash;
use crate::storage::pager::Pager;
use crate::storage::spill::decode_stored_tuple;
use crate::storage::vfs::{self, Storage};
use crate::value::{Heading, Ident, RelationValue, Tuple, TypeRef, Value};

use super::expr::{eval_bool, eval_extend_item, eval_group_aggregate, eval_scalar};
use super::hashspill;
use super::image::with_store;

#[path = "tclose.rs"]
mod tclose;
use super::interpret::{eval_aggregate_hosted, eval_bool_hosted, eval_scalar_hosted};

/// A plan opened on one transaction. `next` borrows the pager for the cursor's life.
pub(crate) struct QueryCursor<'a, S: Storage> {
    pager: &'a mut Pager<S>,
    heading: Heading,
    ctx: Ctx,
    root: Node,
}

pub(super) struct Ctx {
    pub(super) fuel: u64,
    pub(super) fuel_budget: u64,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) params: Vec<Value>,
    pub(super) types: TypeEnv,
    pub(super) rels: HashMap<RelId, ExecRel>,
    pub(super) sort_memory: usize,
    pub(super) db_path: PathBuf,
    /// Run files this cursor must unlink, including after an error.
    pub(super) runs: Vec<PathBuf>,
    pub(super) hash_memory: usize,
    pub(super) hash_used: usize,
    /// Materialized `WITH` values, indexed by the planner slot. A hole is an inlined binding.
    pub(super) withs: Vec<Option<RelationValue>>,
    /// Stored relations loaded for a nested expression that is not an image probe.
    pub(super) loaded: HashMap<RelId, RelationValue>,
    /// Full stored tuples grouped by image join ordinals.
    pub(super) image_groups: HashMap<(RelId, Vec<u16>), HashMap<Vec<u8>, Vec<Tuple>>>,
    /// Image hash tables that did not fit. Lookup reads one key's partition.
    pub(super) image_spills: HashMap<(RelId, Vec<u16>), ImageSpill>,
    /// Operand of an image that shares no attribute with the current tuple.
    pub(super) image_full: HashMap<RelId, Vec<Tuple>>,
}

/// Partitioned image of one stored relation. `nodes` is keyed by the bucket prefix.
pub(super) struct ImageSpill {
    pub(super) columns: Vec<Layout>,
    pub(super) ords: Vec<u16>,
    pub(super) nodes: HashMap<Vec<u8>, BTreeMap<u8, PathBuf>>,
}

#[derive(Clone)]
pub(super) struct ExecRel {
    pub(super) root: u32,
    pub(super) columns: Vec<Layout>,
    pub(super) indexes: Vec<ExecIndex>,
}

#[derive(Clone)]
pub(super) struct ExecIndex {
    pub(super) id: u32,
    pub(super) root: u32,
    pub(super) unique: bool,
    pub(super) clustered: bool,
    pub(super) sort: bool,
    pub(super) attrs: Vec<u16>,
}

#[derive(Clone)]
struct ScanSpec {
    rel: RelId,
    index: u32,
    start: Vec<BoundScalar>,
    start_inclusive: bool,
    end: Vec<BoundScalar>,
    end_inclusive: bool,
    stop: Option<BoundScalar>,
}

/// One opened index range. `left` is the remaining `TOP` stop, when the plan has one.
struct OpenScan {
    range: btree::Range,
    clustered: bool,
    /// Clustered root. A secondary index payload is a key in this tree.
    root: u32,
    columns: Vec<Layout>,
    left: Option<u64>,
}

enum ScanCursor {
    Pending,
    Open(OpenScan),
    Done,
}

enum Node {
    Scan {
        spec: ScanSpec,
        cursor: ScanCursor,
    },
    Lookup {
        rel: RelId,
        index: u32,
        key: Vec<BoundScalar>,
        state: Once,
    },
    Filter {
        input: Box<Node>,
        heading: Heading,
        pred: BoundBool,
    },
    Project {
        input: Box<Node>,
        keep: Vec<u16>,
        seen: Option<HashSet<Vec<u8>>>,
    },
    Distinct {
        input: Box<Node>,
        seen: HashSet<Vec<u8>>,
    },
    Literal {
        rows: Vec<Vec<BoundScalar>>,
        pos: usize,
    },
    Sort {
        input: Box<Node>,
        keys: Vec<u16>,
        heading: Heading,
        state: Box<SortState>,
    },
    HashJoin {
        build: Box<Node>,
        probe: Box<Node>,
        build_heading: Heading,
        probe_heading: Heading,
        on: Vec<(u16, u16)>,
        build_is_left: bool,
        state: Box<HashState>,
    },
    MergeJoin {
        left: Box<Node>,
        right: Box<Node>,
        on: Vec<(u16, u16)>,
        state: Box<MergeState>,
    },
    Nested {
        left: Box<Node>,
        right: Box<Node>,
        state: Box<NestState>,
    },
    Semi {
        outer: Box<Node>,
        inner: Box<Node>,
        outer_heading: Heading,
        inner_heading: Heading,
        on: Vec<(u16, u16)>,
        anti: bool,
        state: Box<SemiState>,
    },
    IndexJoin {
        outer: Box<Node>,
        outer_is_left: bool,
        rel: RelId,
        index: u32,
        key: Vec<BoundScalar>,
        shared_right: Vec<u16>,
        lookup: bool,
        state: Box<IndexState>,
    },
    IndexSemi {
        outer: Box<Node>,
        rel: RelId,
        index: u32,
        key: Vec<BoundScalar>,
        lookup: bool,
        anti: bool,
    },
    DistinctScan {
        rel: RelId,
        index: u32,
        from: Vec<u16>,
        rows: Option<Vec<Tuple>>,
        pos: usize,
    },
    DistinctCount {
        rel: RelId,
        index: u32,
        from: Vec<u16>,
        aggs: usize,
        rows: Option<Vec<Tuple>>,
        pos: usize,
    },
    DistinctProbe {
        outer: Box<Node>,
        rel: RelId,
        index: u32,
        key: Vec<u16>,
        emit_when_present: bool,
    },
    DistinctUnion {
        kept: Box<Node>,
        rel: RelId,
        index: u32,
        key: Vec<u16>,
        from: Vec<u16>,
        state: Box<DistinctUnionState>,
    },
    HashSet {
        left: Box<Node>,
        right: Box<Node>,
        left_heading: Heading,
        right_heading: Heading,
        op: SetKind,
        state: Box<SetState>,
    },
    Extend {
        input: Box<Node>,
        heading: Heading,
        items: Vec<BoundScalar>,
    },
    Aggregate {
        input: Box<Node>,
        input_heading: Heading,
        group: Vec<u16>,
        aggs: Vec<BoundAgg>,
        agg_types: Vec<TypeRef>,
        stream: bool,
        state: Box<AggState>,
    },
    Group {
        input: Box<Node>,
        input_heading: Heading,
        cols: Vec<u16>,
        nested: Heading,
        keep: Vec<u16>,
        state: Box<GroupState>,
    },
    Wrap {
        input: Box<Node>,
        cols: Vec<u16>,
        keep: Vec<u16>,
    },
    Ungroup {
        input: Box<Node>,
        attr: u16,
        name: Ident,
        nested: Heading,
        state: Box<UngroupState>,
    },
    Unwrap {
        input: Box<Node>,
        attr: u16,
        name: Ident,
        width: usize,
    },
    Top {
        input: Box<Node>,
        spec: TopSpec,
        state: Box<TopState>,
    },
    TClose {
        input: Box<Node>,
        heading: Heading,
        from: u16,
        to: u16,
        state: Box<tclose::TCloseState>,
    },
    Materialize {
        input: Box<Node>,
        body: Box<Node>,
        heading: Heading,
        slot: u16,
        state: Box<MatState>,
    },
    WithRead {
        slot: u16,
        rows: Option<Vec<Tuple>>,
        pos: usize,
    },
    Empty,
}

enum HashState {
    Start,
    Probe {
        map: HashMap<Vec<u8>, Vec<Tuple>>,
        held: usize,
        probe: Option<Tuple>,
        matches: Vec<Tuple>,
        pos: usize,
    },
    Parts {
        stack: Vec<PartFrame>,
        build_columns: Vec<Layout>,
        probe_columns: Vec<Layout>,
        map: HashMap<Vec<u8>, Vec<Tuple>>,
        held: usize,
        reader: Option<hashspill::TupleReader>,
        current: Option<Tuple>,
        matches: Vec<Tuple>,
        pos: usize,
    },
}

struct PartFrame {
    depth: u32,
    build: BTreeMap<u8, PathBuf>,
    probe: BTreeMap<u8, PathBuf>,
    buckets: Vec<u8>,
    index: usize,
}

enum MergeState {
    Scan {
        left: Option<Tuple>,
        right: Option<Tuple>,
        primed: bool,
    },
    Emit {
        lefts: Vec<Tuple>,
        rights: Vec<Tuple>,
        li: usize,
        ri: usize,
        next_left: Option<Tuple>,
        next_right: Option<Tuple>,
    },
    DrainLeft,
    DrainRight,
    Done,
}

struct NestState {
    right: Option<Vec<Tuple>>,
    left: Option<Tuple>,
    pos: usize,
}

enum SemiState {
    Start,
    Mem {
        keys: HashSet<Vec<u8>>,
        held: usize,
    },
    Disk {
        stack: Vec<PairFrame>,
        keys: HashSet<Vec<u8>>,
        held: usize,
        reader: Option<hashspill::TupleReader>,
        outer_columns: Vec<Layout>,
        inner_columns: Vec<Layout>,
    },
}

struct IndexState {
    outer: Option<Tuple>,
    matches: Vec<Tuple>,
    pos: usize,
}

#[derive(Clone, Copy)]
enum SetKind {
    Union,
    Minus,
    Intersect,
}

enum SetState {
    Build,
    /// `right` holds encoded right keys. Union also keeps those tuples.
    /// `held` is the right side. `seen_bytes` is the left keys read so far.
    Left {
        seen: HashSet<Vec<u8>>,
        right: HashSet<Vec<u8>>,
        extra: Vec<Tuple>,
        held: usize,
        seen_bytes: usize,
    },
    Extra {
        seen: HashSet<Vec<u8>>,
        rows: Vec<Tuple>,
        pos: usize,
        held: usize,
    },
    Disk {
        stack: Vec<PairFrame>,
        left_columns: Vec<Layout>,
        right_columns: Vec<Layout>,
        pending: Vec<Tuple>,
        pos: usize,
    },
    Done,
}

struct PairFrame {
    depth: u32,
    left: BTreeMap<u8, PathBuf>,
    right: BTreeMap<u8, PathBuf>,
    buckets: Vec<u8>,
    index: usize,
}

struct AggState {
    ready: bool,
    groups: Vec<Vec<Tuple>>,
    pos: usize,
    buf: Vec<Tuple>,
    key: Option<Vec<Value>>,
    pending: Option<Tuple>,
    saw: bool,
    done: bool,
    held: usize,
    spill: Option<SpillSource>,
}

struct GroupState {
    ready: bool,
    /// Keep-key tuple, then the input tuples that share it.
    groups: Vec<(Tuple, Vec<Tuple>)>,
    pos: usize,
    pending: Option<Tuple>,
    held: usize,
    spill: Option<SpillSource>,
}

struct SpillSource {
    stack: Vec<OneSide>,
    columns: Vec<Layout>,
    pending: Vec<Tuple>,
    pos: usize,
}

struct OneSide {
    depth: u32,
    parts: BTreeMap<u8, PathBuf>,
    buckets: Vec<u8>,
    index: usize,
}

struct UngroupState {
    outer: Option<Tuple>,
    inner: Vec<Tuple>,
    pos: usize,
}

struct MatState {
    started: bool,
    rows: Vec<Tuple>,
}

enum SortState {
    Pending,
    Memory { rows: Vec<Tuple>, pos: usize },
    Merge(Box<Merge>),
}

struct Merge {
    columns: Vec<Layout>,
    runs: Vec<Run>,
    heap: BinaryHeap<HeapItem>,
}

struct Run {
    file: File,
}

struct Buffered {
    tuple: Tuple,
    bytes: Vec<u8>,
}

struct TopSpec {
    from: BoundScalar,
    to: BoundScalar,
    by: Vec<u16>,
    ord: Option<u16>,
    ordered: bool,
}

enum TopState {
    Pending,
    Stream { pos: u64, from: u64, to: u64 },
    Rows { rows: Vec<Tuple>, pos: usize },
    Done,
}

/// Largest `BY` key first, so the peek is the worst tuple still kept.
struct TopItem {
    tuple: Tuple,
    by: Vec<u16>,
    bytes: usize,
}

/// Smallest tuple first. `run` breaks ties so the heap order is total.
struct HeapItem {
    tuple: Tuple,
    keys: Vec<u16>,
    run: usize,
}

enum Once {
    Pending,
    Ready(Option<Tuple>),
    Done,
}

impl<'a, S: Storage> Drop for QueryCursor<'a, S> {
    fn drop(&mut self) {
        for path in &self.ctx.runs {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        for path in &self.runs {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl<'a, S: Storage> QueryCursor<'a, S> {
    pub(crate) fn heading(&self) -> &Heading {
        &self.heading
    }

    pub(crate) fn next(&mut self) -> Result<Option<Tuple>> {
        step(self.pager, &mut self.ctx, &mut self.root)
    }

    pub(crate) fn collect(mut self) -> Result<RelationValue> {
        let heading = self.heading.clone();
        let mut rows = Vec::new();
        while let Some(tuple) = self.next()? {
            rows.push(tuple);
        }
        RelationValue::try_new(heading, rows)
    }

    /// Fuel spent by [`Self::next`] so far.
    pub(crate) fn fuel_spent(&self) -> u64 {
        self.ctx.fuel_budget.saturating_sub(self.ctx.fuel)
    }

    /// [`Self::collect`] plus the fuel it spent.
    pub(crate) fn collect_spent(mut self) -> Result<(RelationValue, u64)> {
        let heading = self.heading.clone();
        let mut rows = Vec::new();
        while let Some(tuple) = self.next()? {
            rows.push(tuple);
        }
        let spent = self.fuel_spent();
        Ok((RelationValue::try_new(heading, rows)?, spent))
    }
}

/// Fuel, cancel, and the sort spill budget for one cursor.
pub(crate) struct QueryLimits {
    pub(crate) fuel: u64,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) sort_memory: usize,
    pub(crate) hash_memory: usize,
    pub(crate) db_path: PathBuf,
}

/// Run one write statement. The caller makes the statement savepoint.
///
/// Every input is drained before any tuple is modified, so each arm sees the
/// pre-statement tree. `Ok` is the number of tuples inserted, deleted, and
/// updated, and the fuel that scan spent. A root swap counts every old tuple
/// and every new tuple. A false inclusion restores nothing by itself; the
/// caller restores `stmt_undo`.
pub(crate) fn execute_write<S: Storage>(
    pager: &mut Pager<S>,
    writes: &[AstWrite],
    limits: QueryLimits,
) -> Result<(u64, u64)> {
    let mut snap = load_snapshot(pager)?;
    snap.params.clear();
    let bound = bind_writes(&mut snap, writes)?;
    let planned = physical::plan(&rewrite(&lower(&bound)?)?, &phys_catalog(pager, &snap)?)?;
    let rels = exec_rels(pager, &snap)?;
    let mut ctx = Ctx {
        fuel: limits.fuel,
        fuel_budget: limits.fuel,
        cancel: limits.cancel,
        params: Vec::new(),
        types: snap.types.clone(),
        rels,
        sort_memory: limits.sort_memory,
        db_path: limits.db_path,
        runs: Vec::new(),
        hash_memory: limits.hash_memory,
        hash_used: 0,
        withs: Vec::new(),
        loaded: HashMap::new(),
        image_groups: HashMap::new(),
        image_spills: HashMap::new(),
        image_full: HashMap::new(),
    };
    let rows = run_write(pager, &mut ctx, &snap, &planned)?;
    Ok((rows, ctx.fuel_budget.saturating_sub(ctx.fuel)))
}

/// A bound, rewritten, planned statement. Parameter types are in position order.
pub(crate) struct Compiled {
    /// `$1` is index 0.
    pub(crate) params: Vec<TypeRef>,
    /// Types observed while binding, including instantiations that bind created.
    pub(crate) types: TypeEnv,
    /// Physical plan. It stores ids and ordinals, not pool pointers.
    pub(crate) op: PhysOp,
}

/// Plan a query. Parameter types come from `CAST` and from comparisons.
pub(crate) fn plan_query<S: Storage>(pager: &mut Pager<S>, expr: &RelExpr) -> Result<Compiled> {
    let mut snap = load_snapshot(pager)?;
    snap.params.clear();
    let (bound, params) = bind_query_infer(&mut snap, expr)?;
    let op = physical::plan(&rewrite(&lower(&bound)?)?, &phys_catalog(pager, &snap)?)?;
    check_supported(&op)?;
    Ok(Compiled {
        params,
        types: snap.types,
        op,
    })
}

/// Plan a write. The caller still makes the statement savepoint.
pub(crate) fn plan_write<S: Storage>(
    pager: &mut Pager<S>,
    writes: &[AstWrite],
) -> Result<Compiled> {
    let mut snap = load_snapshot(pager)?;
    snap.params.clear();
    let (bound, params) = bind_writes_infer(&mut snap, writes)?;
    let op = physical::plan(&rewrite(&lower(&bound)?)?, &phys_catalog(pager, &snap)?)?;
    Ok(Compiled {
        params,
        types: snap.types,
        op,
    })
}

/// Plan a query or a write and return the explain relation. This does not execute it.
///
/// `CHECK`, DDL, and a nested `EXPLAIN` stay unsupported. A writer is planned
/// here even though a query cursor rejects one.
pub(crate) fn explain_statement<S: Storage>(
    pager: &mut Pager<S>,
    statement: &Statement,
) -> Result<RelationValue> {
    match statement {
        Statement::Expr(expr) => {
            let mut snap = load_snapshot(pager)?;
            snap.params.clear();
            let (bound, _) = bind_query_infer(&mut snap, expr)?;
            explain_bound(pager, &snap, &bound)
        }
        Statement::Writes(arms) => {
            let mut snap = load_snapshot(pager)?;
            snap.params.clear();
            let (bound, _) = bind_writes_infer(&mut snap, arms)?;
            explain_bound(pager, &snap, &bound)
        }
        _ => Err(Error::new(
            ErrorKind::Unsupported("explain"),
            "explain is not implemented",
        )),
    }
}

fn explain_bound<S: Storage>(
    pager: &mut Pager<S>,
    snap: &CatalogSnapshot,
    bound: &Bound,
) -> Result<RelationValue> {
    let lowered = lower(bound)?;
    let rewritten = rewrite(&lowered)?;
    let catalog = phys_catalog(pager, snap)?;
    let plan = physical::plan(&rewritten, &catalog)?;
    physical::explain(&rewritten, &plan, &catalog)
}

/// Run a plan that was built earlier. Roots are read again.
pub(crate) fn open_planned<'a, S: Storage>(
    pager: &'a mut Pager<S>,
    op: &PhysOp,
    types: TypeEnv,
    params: &[Value],
    limits: QueryLimits,
) -> Result<QueryCursor<'a, S>> {
    check_supported(op)?;
    let snap = load_snapshot(pager)?;
    let heading = op.heading.clone();
    let rels = exec_rels(pager, &snap)?;
    let root = build(op)?;
    Ok(QueryCursor {
        pager,
        heading,
        ctx: limits_ctx(limits, params, types, rels),
        root,
    })
}

/// Run a prepared write. Inclusion is checked after the install.
pub(crate) fn execute_planned_write<S: Storage>(
    pager: &mut Pager<S>,
    op: &PhysOp,
    types: TypeEnv,
    params: &[Value],
    limits: QueryLimits,
) -> Result<(u64, u64)> {
    let snap = load_snapshot(pager)?;
    let rels = exec_rels(pager, &snap)?;
    let mut ctx = limits_ctx(limits, params, types, rels);
    let rows = run_write(pager, &mut ctx, &snap, op)?;
    Ok((rows, ctx.fuel_budget.saturating_sub(ctx.fuel)))
}

fn limits_ctx(
    limits: QueryLimits,
    params: &[Value],
    types: TypeEnv,
    rels: HashMap<RelId, ExecRel>,
) -> Ctx {
    Ctx {
        fuel: limits.fuel,
        fuel_budget: limits.fuel,
        cancel: limits.cancel,
        params: params.to_vec(),
        types,
        rels,
        sort_memory: limits.sort_memory,
        db_path: limits.db_path,
        runs: Vec::new(),
        hash_memory: limits.hash_memory,
        hash_used: 0,
        withs: Vec::new(),
        loaded: HashMap::new(),
        image_groups: HashMap::new(),
        image_spills: HashMap::new(),
        image_full: HashMap::new(),
    }
}

/// Values must match the types stored at prepare. `$1` is `params[0]`.
pub(crate) fn check_params(types: &TypeEnv, expected: &[TypeRef], params: &[Value]) -> Result<()> {
    if params.len() != expected.len() {
        return Err(Error::type_error("parameter count does not match"));
    }
    for (index, (value, ty)) in params.iter().zip(expected).enumerate() {
        let actual = param_type(types, value)?;
        if &actual != ty {
            let number = index.saturating_add(1);
            return Err(Error::type_error(format!(
                "parameter ${number} has the wrong type"
            )));
        }
    }
    Ok(())
}

/// Bind, rewrite, and plan `expr`. The cursor borrows `pager`.
pub(crate) fn open_query<'a, S: Storage>(
    pager: &'a mut Pager<S>,
    expr: &RelExpr,
    params: &[Value],
    limits: QueryLimits,
) -> Result<QueryCursor<'a, S>> {
    open_query_in(pager, expr, params, limits, None)
}

/// [`open_query`] with a `Sort` wrapped around the planned tree.
#[cfg(test)]
pub(crate) fn open_query_sorted<'a, S: Storage>(
    pager: &'a mut Pager<S>,
    expr: &RelExpr,
    params: &[Value],
    limits: QueryLimits,
    keys: &[u16],
) -> Result<QueryCursor<'a, S>> {
    open_query_in(pager, expr, params, limits, Some(keys))
}

fn open_query_in<'a, S: Storage>(
    pager: &'a mut Pager<S>,
    expr: &RelExpr,
    params: &[Value],
    limits: QueryLimits,
    sort_keys: Option<&[u16]>,
) -> Result<QueryCursor<'a, S>> {
    let mut snap = load_snapshot(pager)?;
    snap.params = param_types(&snap.types, params)?;
    let bound = bind_query(&mut snap, expr)?;
    let mut planned = physical::plan(&rewrite(&lower(&bound)?)?, &phys_catalog(pager, &snap)?)?;
    if let Some(keys) = sort_keys {
        planned = PhysOp {
            heading: planned.heading.clone(),
            order: Order::Keys(keys.to_vec()),
            est_rows: planned.est_rows,
            kind: PhysKind::Sort {
                input: Box::new(planned),
                keys: keys.to_vec(),
            },
        };
    }
    check_supported(&planned)?;
    let heading = planned.heading.clone();
    let rels = exec_rels(pager, &snap)?;
    let root = build(&planned)?;
    Ok(QueryCursor {
        pager,
        heading,
        ctx: Ctx {
            fuel: limits.fuel,
            fuel_budget: limits.fuel,
            cancel: limits.cancel,
            params: params.to_vec(),
            types: snap.types,
            rels,
            sort_memory: limits.sort_memory,
            db_path: limits.db_path,
            runs: Vec::new(),
            hash_memory: limits.hash_memory,
            hash_used: 0,
            withs: Vec::new(),
            loaded: HashMap::new(),
            image_groups: HashMap::new(),
            image_spills: HashMap::new(),
            image_full: HashMap::new(),
        },
        root,
    })
}

fn param_types(types: &TypeEnv, params: &[Value]) -> Result<Vec<TypeRef>> {
    let mut out = Vec::with_capacity(params.len());
    for value in params {
        out.push(param_type(types, value)?);
    }
    Ok(out)
}

fn param_type(types: &TypeEnv, value: &Value) -> Result<TypeRef> {
    match value {
        Value::Bool(_) => Ok(named("Bool")),
        Value::Int(_) => Ok(named("Int")),
        Value::Text(_) => Ok(named("Text")),
        Value::Bytes(_) => Ok(named("Bytes")),
        Value::Dec {
            precision, scale, ..
        } => TypeRef::dec(*precision, *scale),
        Value::Nominal { type_id, .. } | Value::Sum { type_id, .. } => types
            .ids
            .get(type_id)
            .cloned()
            .ok_or_else(|| Error::type_error("unknown type id")),
        Value::Tuple(_) => Err(Error::type_error("a tuple parameter has no heading")),
        Value::Relation(_) => Err(Error::type_error("a relation parameter has no heading")),
    }
}

fn named(name: &'static str) -> TypeRef {
    TypeRef::named(Ident::builtin(name))
}

fn phys_catalog<S: Storage>(pager: &mut Pager<S>, snap: &CatalogSnapshot) -> Result<PhysCatalog> {
    let mut catalog = PhysCatalog::new();
    for (name, stored) in &snap.rels {
        if stored.kind == RelKind::View {
            continue;
        }
        let rel = exec_rel(pager, name.as_str(), &stored.heading)?;
        let mut indexes = Vec::with_capacity(rel.indexes.len());
        for index in &rel.indexes {
            let distinct = hash::is_distinct(pager, index.root)?;
            let groups = if distinct {
                hash::group_count(pager, index.root)?
            } else {
                0
            };
            indexes.push(IndexStat {
                id: index.id,
                attrs: index.attrs.clone(),
                unique: index.unique,
                clustered: index.clustered,
                sort: index.sort,
                distinct,
                groups,
                height: 1,
                overflow: 0,
            });
        }
        let cardinality = tuple_count(pager, rel.root)?;
        catalog.insert(
            stored.id,
            RelStat {
                cardinality,
                indexes,
            },
        );
    }
    Ok(catalog)
}

fn exec_rels<S: Storage>(
    pager: &mut Pager<S>,
    snap: &CatalogSnapshot,
) -> Result<HashMap<RelId, ExecRel>> {
    let mut rels = HashMap::new();
    for (name, stored) in &snap.rels {
        if stored.kind == RelKind::View {
            continue;
        }
        rels.insert(stored.id, exec_rel(pager, name.as_str(), &stored.heading)?);
    }
    Ok(rels)
}

fn exec_rel<S: Storage>(pager: &mut Pager<S>, name: &str, heading: &Heading) -> Result<ExecRel> {
    let mut root = None;
    for row in catalog_rows(pager, "sys.Relations")? {
        if text_at(&row, 0)? != name {
            continue;
        }
        root = Some(u32_at(&row, 3)?);
    }
    let root = root.ok_or_else(|| corrupt("catalog relation"))?;
    let mut columns = Vec::with_capacity(heading.len());
    for attr in heading.attrs() {
        columns.push(layout_of(pager, &spell_type(&attr.ty))?);
    }
    let mut indexes = Vec::new();
    for row in catalog_rows(pager, "sys.Indexes")? {
        if text_at(&row, 2)? != name {
            continue;
        }
        let index_name = text_at(&row, 0)?;
        indexes.push(ExecIndex {
            id: u32_at(&row, 1)?,
            root: u32_at(&row, 3)?,
            unique: bool_at(&row, 4)?,
            clustered: bool_at(&row, 5)?,
            sort: bool_at(&row, 6)?,
            attrs: index_ordinals(pager, heading, &index_name)?,
        });
    }
    if indexes.iter().filter(|index| index.clustered).count() != 1 {
        return Err(corrupt("catalog index"));
    }
    Ok(ExecRel {
        root,
        columns,
        indexes,
    })
}

fn index_ordinals<S: Storage>(
    pager: &mut Pager<S>,
    heading: &Heading,
    index_name: &str,
) -> Result<Vec<u16>> {
    let mut parts = Vec::new();
    for row in catalog_rows(pager, "sys.IndexAttrs")? {
        if text_at(&row, 0)? != index_name {
            continue;
        }
        let position = usize::try_from(int_at(&row, 1)?).map_err(|_| corrupt("catalog index"))?;
        parts.push((position, text_at(&row, 2)?));
    }
    parts.sort_by_key(|(position, _)| *position);
    let mut ordinals = Vec::with_capacity(parts.len());
    for (expected, (position, attr_name)) in parts.into_iter().enumerate() {
        if position != expected {
            return Err(corrupt("catalog index"));
        }
        let ident = Ident::new(&attr_name).map_err(|_| corrupt("catalog index"))?;
        let Some(attr) = heading.get(&ident) else {
            return Err(corrupt("catalog index"));
        };
        ordinals.push(attr.ordinal);
    }
    if ordinals.is_empty() {
        return Err(corrupt("catalog index"));
    }
    Ok(ordinals)
}

fn check_supported(op: &PhysOp) -> Result<()> {
    supported(&op.kind)?;
    for child in inputs(&op.kind) {
        check_supported(child)?;
    }
    Ok(())
}

fn inputs(kind: &PhysKind) -> Vec<&PhysOp> {
    match kind {
        PhysKind::Filter { input, .. }
        | PhysKind::Project { input, .. }
        | PhysKind::HashDistinct { input }
        | PhysKind::Sort { input, .. }
        | PhysKind::Extend { input, .. }
        | PhysKind::HashAggregate { input, .. }
        | PhysKind::StreamAggregate { input, .. }
        | PhysKind::Group { input, .. }
        | PhysKind::TClose { input, .. }
        | PhysKind::Ungroup { input, .. }
        | PhysKind::Wrap { input, .. }
        | PhysKind::Unwrap { input, .. }
        | PhysKind::Top { input, .. }
        | PhysKind::IndexNestedLoop { outer: input, .. }
        | PhysKind::IndexSemi { outer: input, .. }
        | PhysKind::IndexAnti { outer: input, .. } => vec![input],
        PhysKind::HashJoin { build, probe, .. }
        | PhysKind::MergeJoin {
            left: build,
            right: probe,
            ..
        }
        | PhysKind::NestedLoop {
            left: build,
            right: probe,
        }
        | PhysKind::HashUnion {
            left: build,
            right: probe,
        }
        | PhysKind::HashMinus {
            left: build,
            right: probe,
        }
        | PhysKind::HashIntersect {
            left: build,
            right: probe,
        } => vec![build, probe],
        PhysKind::HashSemi { outer, inner, .. } | PhysKind::HashAnti { outer, inner, .. } => {
            vec![outer, inner]
        }
        PhysKind::DistinctProbe { outer, .. } | PhysKind::DistinctUnion { kept: outer, .. } => {
            vec![outer]
        }
        PhysKind::Materialize { input, body, .. } => vec![input, body],
        _ => Vec::new(),
    }
}

fn supported(kind: &PhysKind) -> Result<()> {
    let name = match kind {
        PhysKind::IndexScan { .. }
        | PhysKind::IndexLookup { .. }
        | PhysKind::Filter { .. }
        | PhysKind::Project { .. }
        | PhysKind::HashDistinct { .. }
        | PhysKind::Sort { .. }
        | PhysKind::HashJoin { .. }
        | PhysKind::MergeJoin { .. }
        | PhysKind::IndexNestedLoop { .. }
        | PhysKind::NestedLoop { .. }
        | PhysKind::HashSemi { .. }
        | PhysKind::HashAnti { .. }
        | PhysKind::IndexSemi { .. }
        | PhysKind::IndexAnti { .. }
        | PhysKind::HashUnion { .. }
        | PhysKind::HashMinus { .. }
        | PhysKind::HashIntersect { .. }
        | PhysKind::DistinctScan { .. }
        | PhysKind::DistinctCount { .. }
        | PhysKind::DistinctProbe { .. }
        | PhysKind::DistinctUnion { .. }
        | PhysKind::Extend { .. }
        | PhysKind::HashAggregate { .. }
        | PhysKind::StreamAggregate { .. }
        | PhysKind::Group { .. }
        | PhysKind::TClose { .. }
        | PhysKind::Ungroup { .. }
        | PhysKind::Wrap { .. }
        | PhysKind::Unwrap { .. }
        | PhysKind::Top { .. }
        | PhysKind::Materialize { .. }
        | PhysKind::WithRead { .. }
        | PhysKind::Literal { .. }
        | PhysKind::Empty => return Ok(()),
        PhysKind::DeltaInsert { .. }
        | PhysKind::DeltaUnion { .. }
        | PhysKind::DeltaMinus { .. }
        | PhysKind::DeltaDelete { .. }
        | PhysKind::DeltaUpdate { .. }
        | PhysKind::Replace { .. }
        | PhysKind::MultiWrite { .. } => "write",
    };
    Err(Error::new(
        ErrorKind::Unsupported(name),
        "operator is not implemented",
    ))
}

fn build(op: &PhysOp) -> Result<Node> {
    Ok(match &op.kind {
        PhysKind::IndexScan {
            rel,
            index,
            start,
            start_inclusive,
            end,
            end_inclusive,
            stop,
        } => Node::Scan {
            spec: ScanSpec {
                rel: *rel,
                index: *index,
                start: start.clone(),
                start_inclusive: *start_inclusive,
                end: end.clone(),
                end_inclusive: *end_inclusive,
                stop: stop.clone(),
            },
            cursor: ScanCursor::Pending,
        },
        PhysKind::IndexLookup {
            rel, index, key, ..
        } => Node::Lookup {
            rel: *rel,
            index: *index,
            key: key.clone(),
            state: Once::Pending,
        },
        PhysKind::Filter { input, pred } => Node::Filter {
            heading: input.heading.clone(),
            input: Box::new(build(input)?),
            pred: pred.clone(),
        },
        PhysKind::Project {
            input,
            keep,
            need_distinct,
        } => Node::Project {
            input: Box::new(build(input)?),
            keep: keep.clone(),
            seen: need_distinct.then(HashSet::new),
        },
        PhysKind::HashDistinct { input } => Node::Distinct {
            input: Box::new(build(input)?),
            seen: HashSet::new(),
        },
        PhysKind::Literal { rows } => Node::Literal {
            rows: rows.clone(),
            pos: 0,
        },
        PhysKind::Sort { input, keys } => Node::Sort {
            heading: input.heading.clone(),
            keys: keys.clone(),
            input: Box::new(build(input)?),
            state: Box::new(SortState::Pending),
        },
        PhysKind::HashJoin {
            build: child,
            probe,
            on,
            build_is_left,
        } => Node::HashJoin {
            build: Box::new(build(child)?),
            probe: Box::new(build(probe)?),
            build_heading: child.heading.clone(),
            probe_heading: probe.heading.clone(),
            on: on.clone(),
            build_is_left: *build_is_left,
            state: Box::new(HashState::Start),
        },
        PhysKind::MergeJoin { left, right, on } => Node::MergeJoin {
            left: Box::new(build(left)?),
            right: Box::new(build(right)?),
            on: on.clone(),
            state: Box::new(MergeState::Scan {
                left: None,
                right: None,
                primed: false,
            }),
        },
        PhysKind::NestedLoop { left, right } => Node::Nested {
            left: Box::new(build(left)?),
            right: Box::new(build(right)?),
            state: Box::new(NestState {
                right: None,
                left: None,
                pos: 0,
            }),
        },
        PhysKind::HashSemi { outer, inner, on } => Node::Semi {
            outer: Box::new(build(outer)?),
            inner: Box::new(build(inner)?),
            outer_heading: outer.heading.clone(),
            inner_heading: inner.heading.clone(),
            on: on.clone(),
            anti: false,
            state: Box::new(SemiState::Start),
        },
        PhysKind::HashAnti { outer, inner, on } => Node::Semi {
            outer: Box::new(build(outer)?),
            inner: Box::new(build(inner)?),
            outer_heading: outer.heading.clone(),
            inner_heading: inner.heading.clone(),
            on: on.clone(),
            anti: true,
            state: Box::new(SemiState::Start),
        },
        PhysKind::IndexNestedLoop {
            outer,
            outer_is_left,
            rel,
            index,
            key,
            inner_attrs,
            lookup,
        } => Node::IndexJoin {
            outer: Box::new(build(outer)?),
            outer_is_left: *outer_is_left,
            rel: *rel,
            index: *index,
            key: key.clone(),
            shared_right: shared_right(*outer_is_left, inner_attrs, key),
            lookup: *lookup,
            state: Box::new(IndexState {
                outer: None,
                matches: Vec::new(),
                pos: 0,
            }),
        },
        PhysKind::IndexSemi {
            outer,
            rel,
            index,
            key,
            lookup,
            ..
        } => Node::IndexSemi {
            outer: Box::new(build(outer)?),
            rel: *rel,
            index: *index,
            key: key.clone(),
            lookup: *lookup,
            anti: false,
        },
        PhysKind::IndexAnti {
            outer,
            rel,
            index,
            key,
            lookup,
            ..
        } => Node::IndexSemi {
            outer: Box::new(build(outer)?),
            rel: *rel,
            index: *index,
            key: key.clone(),
            lookup: *lookup,
            anti: true,
        },
        PhysKind::Extend { input, items } => Node::Extend {
            heading: input.heading.clone(),
            items: items.clone(),
            input: Box::new(build(input)?),
        },
        PhysKind::HashAggregate { input, group, aggs } => {
            aggregate_node(&op.heading, input, group, aggs, false)?
        }
        PhysKind::StreamAggregate { input, group, aggs } => {
            aggregate_node(&op.heading, input, group, aggs, true)?
        }
        PhysKind::HashUnion { left, right } => hash_set(left, right, SetKind::Union)?,
        PhysKind::HashMinus { left, right } => hash_set(left, right, SetKind::Minus)?,
        PhysKind::HashIntersect { left, right } => hash_set(left, right, SetKind::Intersect)?,
        PhysKind::Group { input, cols } => group_node(input, cols)?,
        PhysKind::TClose { input, from, to } => tclose::tclose_node(input, *from, *to)?,
        PhysKind::Ungroup { input, attr } => ungroup_node(input, *attr)?,
        PhysKind::Wrap { input, cols } => Node::Wrap {
            keep: keep_ords(&input.heading, cols),
            cols: cols.clone(),
            input: Box::new(build(input)?),
        },
        PhysKind::Unwrap { input, attr } => {
            let (name, nested) = nested_type(&input.heading, *attr, false)?;
            Node::Unwrap {
                name,
                width: nested.len(),
                attr: *attr,
                input: Box::new(build(input)?),
            }
        }
        PhysKind::Top {
            input,
            from,
            to,
            by,
            ord,
            ordered,
        } => Node::Top {
            input: Box::new(build(input)?),
            spec: TopSpec {
                from: from.clone(),
                to: to.clone(),
                by: by.clone(),
                ord: *ord,
                ordered: *ordered,
            },
            state: Box::new(TopState::Pending),
        },
        PhysKind::Materialize { input, body, slot } => Node::Materialize {
            heading: input.heading.clone(),
            slot: *slot,
            input: Box::new(build(input)?),
            body: Box::new(build(body)?),
            state: Box::new(MatState {
                started: false,
                rows: Vec::new(),
            }),
        },
        PhysKind::WithRead { slot } => Node::WithRead {
            slot: *slot,
            rows: None,
            pos: 0,
        },
        PhysKind::Empty => Node::Empty,
        PhysKind::DistinctScan { rel, index, from } => Node::DistinctScan {
            rel: *rel,
            index: *index,
            from: from.clone(),
            rows: None,
            pos: 0,
        },
        PhysKind::DistinctCount {
            rel,
            index,
            from,
            aggs,
        } => Node::DistinctCount {
            rel: *rel,
            index: *index,
            from: from.clone(),
            aggs: *aggs,
            rows: None,
            pos: 0,
        },
        PhysKind::DistinctProbe {
            outer,
            rel,
            index,
            key,
            emit_when_present,
        } => Node::DistinctProbe {
            outer: Box::new(build(outer)?),
            rel: *rel,
            index: *index,
            key: key.clone(),
            emit_when_present: *emit_when_present,
        },
        PhysKind::DistinctUnion {
            kept,
            rel,
            index,
            key,
            from,
        } => Node::DistinctUnion {
            kept: Box::new(build(kept)?),
            rel: *rel,
            index: *index,
            key: key.clone(),
            from: from.clone(),
            state: Box::new(DistinctUnionState::Build),
        },
        _ => return Err(internal("operator")),
    })
}

fn step<S: Storage>(pager: &mut Pager<S>, ctx: &mut Ctx, node: &mut Node) -> Result<Option<Tuple>> {
    poll(ctx)?;
    match node {
        Node::Scan { spec, cursor } => scan_next(pager, ctx, spec, cursor),
        Node::Lookup {
            rel,
            index,
            key,
            state,
        } => lookup_next(pager, ctx, *rel, *index, key, state),
        Node::Filter {
            input,
            heading,
            pred,
        } => {
            let hosted = reads_stored_bool(pred);
            loop {
                let Some(tuple) = step(pager, ctx, input)? else {
                    return Ok(None);
                };
                let keep = if hosted {
                    with_store(pager, ctx, |types, params, host| {
                        eval_bool_hosted(types, params, heading, &tuple, pred, host)
                    })?
                } else {
                    eval_bool(&mut ctx.types, &ctx.params, heading, &tuple, pred)?
                };
                if keep {
                    return Ok(Some(tuple));
                }
            }
        }
        Node::Project { input, keep, seen } => loop {
            let Some(tuple) = step(pager, ctx, input)? else {
                return Ok(None);
            };
            let projected = project(&tuple, keep)?;
            if let Some(seen) = seen
                && !seen.insert(encode_tuple_key(projected.values())?)
            {
                continue;
            }
            return Ok(Some(projected));
        },
        Node::Distinct { input, seen } => loop {
            let Some(tuple) = step(pager, ctx, input)? else {
                return Ok(None);
            };
            if seen.insert(encode_tuple_key(tuple.values())?) {
                return Ok(Some(tuple));
            }
        },
        Node::Literal { rows, pos } => {
            if *pos >= rows.len() {
                return Ok(None);
            }
            let mut values = Vec::with_capacity(rows[*pos].len());
            for scalar in &rows[*pos] {
                values.push(eval_scalar(&mut ctx.types, &ctx.params, scalar)?);
            }
            charge(ctx)?;
            *pos += 1;
            Ok(Some(Tuple::new(values)))
        }
        Node::Sort {
            input,
            keys,
            heading,
            state,
        } => sort_next(pager, ctx, input, keys, heading, state),
        Node::HashJoin {
            build,
            probe,
            build_heading,
            probe_heading,
            on,
            build_is_left,
            state,
        } => hash_join_next(
            pager,
            ctx,
            build,
            probe,
            build_heading,
            probe_heading,
            on,
            *build_is_left,
            state,
        ),
        Node::MergeJoin {
            left,
            right,
            on,
            state,
        } => merge_join_next(pager, ctx, left, right, on, state),
        Node::Nested { left, right, state } => nested_next(pager, ctx, left, right, state),
        Node::Semi {
            outer,
            inner,
            outer_heading,
            inner_heading,
            on,
            anti,
            state,
        } => semi_next(
            pager,
            ctx,
            outer,
            inner,
            outer_heading,
            inner_heading,
            on,
            *anti,
            state,
        ),
        Node::IndexJoin {
            outer,
            outer_is_left,
            rel,
            index,
            key,
            shared_right,
            lookup,
            state,
        } => index_join_next(
            pager,
            ctx,
            outer,
            IndexProbe {
                outer_is_left: *outer_is_left,
                rel: *rel,
                index: *index,
                key,
                shared_right,
                lookup: *lookup,
            },
            state,
        ),
        Node::IndexSemi {
            outer,
            rel,
            index,
            key,
            lookup,
            anti,
        } => index_semi_next(
            pager,
            ctx,
            outer,
            IndexProbe {
                outer_is_left: true,
                rel: *rel,
                index: *index,
                key,
                shared_right: &[],
                lookup: *lookup,
            },
            *anti,
        ),
        Node::Extend {
            input,
            heading,
            items,
        } => extend_next(pager, ctx, input, heading, items),
        Node::Aggregate {
            input,
            input_heading,
            group,
            aggs,
            agg_types,
            stream,
            state,
        } => {
            let spec = AggSpec {
                input_heading,
                group,
                aggs,
                agg_types,
            };
            if *stream {
                stream_agg_next(pager, ctx, input, spec, state)
            } else {
                hash_agg_next(pager, ctx, input, spec, state)
            }
        }
        Node::Group {
            input,
            input_heading,
            cols,
            nested,
            keep,
            state,
        } => group_next(pager, ctx, input, input_heading, cols, nested, keep, state),
        Node::Wrap { input, cols, keep } => wrap_next(pager, ctx, input, cols, keep),
        Node::Ungroup {
            input,
            attr,
            name,
            nested,
            state,
        } => ungroup_next(pager, ctx, input, *attr, name, nested, state),
        Node::Unwrap {
            input,
            attr,
            name,
            width,
        } => unwrap_next(pager, ctx, input, *attr, name, *width),
        Node::Top { input, spec, state } => top_next(pager, ctx, input, spec, state),
        Node::Materialize {
            input,
            body,
            heading,
            slot,
            state,
        } => materialize_next(pager, ctx, input, body, heading, *slot, state),
        Node::WithRead { slot, rows, pos } => with_read_next(ctx, *slot, rows, pos),
        Node::HashSet {
            left,
            right,
            left_heading,
            right_heading,
            op,
            state,
        } => set_next(
            pager,
            ctx,
            left,
            right,
            SetSpec {
                left_heading,
                right_heading,
                op: *op,
            },
            state,
        ),
        Node::DistinctScan {
            rel,
            index,
            from,
            rows,
            pos,
        } => distinct_rows_next(
            pager,
            ctx,
            DistinctSpec {
                rel: *rel,
                index: *index,
                from,
            },
            None,
            rows,
            pos,
        ),
        Node::DistinctCount {
            rel,
            index,
            from,
            aggs,
            rows,
            pos,
        } => distinct_rows_next(
            pager,
            ctx,
            DistinctSpec {
                rel: *rel,
                index: *index,
                from,
            },
            Some(*aggs),
            rows,
            pos,
        ),
        Node::DistinctProbe {
            outer,
            rel,
            index,
            key,
            emit_when_present,
        } => distinct_probe_next(pager, ctx, outer, *rel, *index, key, *emit_when_present),
        Node::DistinctUnion {
            kept,
            rel,
            index,
            key,
            from,
            state,
        } => distinct_union_next(
            pager,
            ctx,
            kept,
            DistinctSpec {
                rel: *rel,
                index: *index,
                from,
            },
            key,
            state,
        ),
        Node::TClose {
            input,
            heading,
            from,
            to,
            state,
        } => tclose::tclose_next(pager, ctx, input, heading, *from, *to, state),
        Node::Empty => Ok(None),
    }
}

enum DistinctUnionState {
    Build,
    Scan {
        kept: Vec<Tuple>,
        kept_keys: Vec<Vec<u8>>,
        seen: HashSet<Vec<u8>>,
        groups: Vec<(Vec<u8>, u64)>,
        pos: usize,
    },
    Rest {
        kept: Vec<Tuple>,
        kept_keys: Vec<Vec<u8>>,
        seen: HashSet<Vec<u8>>,
        pos: usize,
    },
    Done,
}

struct DistinctSpec<'a> {
    rel: RelId,
    index: u32,
    from: &'a [u16],
}

fn distinct_rows_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    spec: DistinctSpec<'_>,
    aggs: Option<usize>,
    rows: &mut Option<Vec<Tuple>>,
    pos: &mut usize,
) -> Result<Option<Tuple>> {
    if rows.is_none() {
        *rows = Some(load_distinct_rows(
            pager, ctx, spec.rel, spec.index, spec.from, aggs,
        )?);
    }
    let Some(rows) = rows.as_ref() else {
        return Err(internal("distinct index"));
    };
    if *pos >= rows.len() {
        return Ok(None);
    }
    let tuple = rows[*pos].clone();
    *pos += 1;
    charge(ctx)?;
    Ok(Some(tuple))
}

fn distinct_probe_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    outer: &mut Node,
    rel_id: RelId,
    index_id: u32,
    key: &[u16],
    emit_when_present: bool,
) -> Result<Option<Tuple>> {
    while let Some(tuple) = step(pager, ctx, outer)? {
        let encoded = encode_tuple_key(&key_values(&tuple, key)?)?;
        let rel = stored(ctx, rel_id)?;
        let index = index_of(&rel, index_id)?;
        let present = hash::contains(pager, index.root, &encoded)?;
        if present == emit_when_present {
            charge(ctx)?;
            return Ok(Some(tuple));
        }
    }
    Ok(None)
}

fn distinct_union_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    kept_node: &mut Node,
    spec: DistinctSpec<'_>,
    key: &[u16],
    state: &mut DistinctUnionState,
) -> Result<Option<Tuple>> {
    loop {
        let current = std::mem::replace(state, DistinctUnionState::Done);
        match current {
            DistinctUnionState::Build => {
                let mut kept = Vec::new();
                let mut kept_keys = Vec::new();
                while let Some(tuple) = step(pager, ctx, kept_node)? {
                    let encoded = encode_tuple_key(&key_values(&tuple, key)?)?;
                    remember(ctx, encoded.len())?;
                    kept_keys.push(encoded);
                    kept.push(tuple);
                }
                let rel = stored(ctx, spec.rel)?;
                let index = index_of(&rel, spec.index)?;
                let groups = hash::groups(pager, index.root)?;
                *state = DistinctUnionState::Scan {
                    kept,
                    kept_keys,
                    seen: HashSet::new(),
                    groups,
                    pos: 0,
                };
            }
            DistinctUnionState::Scan {
                kept,
                kept_keys,
                mut seen,
                groups,
                pos,
            } => {
                if pos >= groups.len() {
                    *state = DistinctUnionState::Rest {
                        kept,
                        kept_keys,
                        seen,
                        pos: 0,
                    };
                    continue;
                }
                let (bytes, count) = &groups[pos];
                if *count == 0 {
                    return Err(Error::new(
                        ErrorKind::Internal("distinct index"),
                        "distinct group is missing",
                    ));
                }
                let tuple = Tuple::new(decode_group(ctx, spec.rel, spec.index, bytes, spec.from)?);
                remember(ctx, bytes.len())?;
                seen.insert(bytes.clone());
                *state = DistinctUnionState::Scan {
                    kept,
                    kept_keys,
                    seen,
                    groups,
                    pos: pos + 1,
                };
                charge(ctx)?;
                return Ok(Some(tuple));
            }
            DistinctUnionState::Rest {
                kept,
                kept_keys,
                mut seen,
                pos,
            } => {
                if pos >= kept.len() {
                    *state = DistinctUnionState::Done;
                    return Ok(None);
                }
                let tuple = kept[pos].clone();
                let fresh = seen.insert(kept_keys[pos].clone());
                *state = DistinctUnionState::Rest {
                    kept,
                    kept_keys,
                    seen,
                    pos: pos + 1,
                };
                if fresh {
                    charge(ctx)?;
                    return Ok(Some(tuple));
                }
            }
            DistinctUnionState::Done => return Ok(None),
        }
    }
}

fn load_distinct_rows<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &Ctx,
    rel_id: RelId,
    index_id: u32,
    from: &[u16],
    aggs: Option<usize>,
) -> Result<Vec<Tuple>> {
    let rel = stored(ctx, rel_id)?;
    let index = index_of(&rel, index_id)?;
    let groups = hash::groups(pager, index.root)?;
    let mut rows = Vec::with_capacity(groups.len());
    for (key, count) in groups {
        if count == 0 {
            return Err(Error::new(
                ErrorKind::Internal("distinct index"),
                "distinct group is missing",
            ));
        }
        let mut values = decode_group(ctx, rel_id, index_id, &key, from)?;
        if let Some(aggs) = aggs {
            let count = i64::try_from(count).map_err(|_| {
                Error::new(ErrorKind::Arithmetic, "COUNT does not fit in an integer")
            })?;
            for _ in 0..aggs {
                values.push(Value::Int(count));
            }
        }
        rows.push(Tuple::new(values));
    }
    Ok(rows)
}

fn decode_group(
    ctx: &Ctx,
    rel_id: RelId,
    index_id: u32,
    key: &[u8],
    from: &[u16],
) -> Result<Vec<Value>> {
    let rel = stored(ctx, rel_id)?;
    let index = index_of(&rel, index_id)?;
    let mut layouts = Vec::with_capacity(index.attrs.len());
    for ord in &index.attrs {
        let layout = rel
            .columns
            .get(usize::from(*ord))
            .ok_or_else(|| internal("ordinal"))?;
        layouts.push(layout.clone());
    }
    let values = decode_tuple_key(key, &layouts)?;
    let mut out = Vec::with_capacity(from.len());
    for pos in from {
        let value = values
            .get(usize::from(*pos))
            .ok_or_else(|| internal("ordinal"))?;
        out.push(value.clone());
    }
    Ok(out)
}

fn hash_set(left: &PhysOp, right: &PhysOp, op: SetKind) -> Result<Node> {
    Ok(Node::HashSet {
        left_heading: left.heading.clone(),
        right_heading: right.heading.clone(),
        left: Box::new(build(left)?),
        right: Box::new(build(right)?),
        op,
        state: Box::new(SetState::Build),
    })
}

struct IndexProbe<'a> {
    outer_is_left: bool,
    rel: RelId,
    index: u32,
    key: &'a [BoundScalar],
    shared_right: &'a [u16],
    lookup: bool,
}

#[derive(Clone, Copy)]
struct SetSpec<'a> {
    left_heading: &'a Heading,
    right_heading: &'a Heading,
    op: SetKind,
}

struct Held {
    key: Vec<u8>,
    tuple: Tuple,
    bytes: usize,
}

enum Collected {
    Mem { rows: Vec<Held>, held: usize },
    Disk(BTreeMap<u8, PathBuf>),
}

fn hash_join_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    build: &mut Node,
    probe: &mut Node,
    build_heading: &Heading,
    probe_heading: &Heading,
    on: &[(u16, u16)],
    build_is_left: bool,
    state: &mut HashState,
) -> Result<Option<Tuple>> {
    let build_ords = if build_is_left {
        left_ords(on)
    } else {
        right_ords(on)
    };
    let probe_ords = if build_is_left {
        right_ords(on)
    } else {
        left_ords(on)
    };
    if matches!(state, HashState::Start) {
        let collected = collect_keyed(pager, ctx, build, 0, |tuple| key_bytes(tuple, &build_ords))?;
        *state = match collected {
            Collected::Mem { rows, held } => HashState::Probe {
                map: held_map(rows),
                held,
                probe: None,
                matches: Vec::new(),
                pos: 0,
            },
            Collected::Disk(build_parts) => {
                let probe_parts =
                    write_keyed(pager, ctx, probe, 0, |tuple| key_bytes(tuple, &probe_ords))?;
                HashState::Parts {
                    stack: vec![part_frame(0, build_parts, probe_parts)],
                    build_columns: heading_layouts(pager, build_heading)?,
                    probe_columns: heading_layouts(pager, probe_heading)?,
                    map: HashMap::new(),
                    held: 0,
                    reader: None,
                    current: None,
                    matches: Vec::new(),
                    pos: 0,
                }
            }
        };
    }
    let shared = right_ords(on);
    match state {
        HashState::Start => Err(internal("join")),
        HashState::Probe {
            map,
            held,
            probe: probe_row,
            matches,
            pos,
        } => probe_map(
            pager,
            ctx,
            probe,
            map,
            held,
            probe_row,
            matches,
            pos,
            &probe_ords,
            &shared,
            build_is_left,
        ),
        HashState::Parts {
            stack,
            build_columns,
            probe_columns,
            map,
            held,
            reader,
            current,
            matches,
            pos,
        } => spill_join_next(
            ctx,
            stack,
            build_columns,
            probe_columns,
            map,
            held,
            reader,
            current,
            matches,
            pos,
            &build_ords,
            &probe_ords,
            &shared,
            build_is_left,
        ),
    }
}

fn probe_map<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    map: &HashMap<Vec<u8>, Vec<Tuple>>,
    held: &mut usize,
    probe: &mut Option<Tuple>,
    matches: &mut Vec<Tuple>,
    pos: &mut usize,
    probe_ords: &[u16],
    shared: &[u16],
    build_is_left: bool,
) -> Result<Option<Tuple>> {
    loop {
        if *pos >= matches.len() {
            let Some(tuple) = step(pager, ctx, input)? else {
                hashspill::release(ctx, *held);
                *held = 0;
                return Ok(None);
            };
            let key = key_bytes(&tuple, probe_ords)?;
            *matches = map.get(&key).cloned().unwrap_or_default();
            *probe = Some(tuple);
            *pos = 0;
        }
        if *pos >= matches.len() {
            continue;
        }
        let probe_tuple = probe.clone().ok_or_else(|| internal("join"))?;
        let build_tuple = matches[*pos].clone();
        let tuple = if build_is_left {
            joined(&build_tuple, &probe_tuple, shared)?
        } else {
            joined(&probe_tuple, &build_tuple, shared)?
        };
        charge(ctx)?;
        *pos += 1;
        return Ok(Some(tuple));
    }
}

fn spill_join_next(
    ctx: &mut Ctx,
    stack: &mut Vec<PartFrame>,
    build_columns: &[Layout],
    probe_columns: &[Layout],
    map: &mut HashMap<Vec<u8>, Vec<Tuple>>,
    held: &mut usize,
    reader: &mut Option<hashspill::TupleReader>,
    current: &mut Option<Tuple>,
    matches: &mut Vec<Tuple>,
    pos: &mut usize,
    build_ords: &[u16],
    probe_ords: &[u16],
    shared: &[u16],
    build_is_left: bool,
) -> Result<Option<Tuple>> {
    loop {
        if *pos < matches.len() {
            let probe_tuple = current.clone().ok_or_else(|| internal("join"))?;
            let build_tuple = matches[*pos].clone();
            let tuple = if build_is_left {
                joined(&build_tuple, &probe_tuple, shared)?
            } else {
                joined(&probe_tuple, &build_tuple, shared)?
            };
            charge(ctx)?;
            *pos += 1;
            return Ok(Some(tuple));
        }
        if let Some(probe) = reader.as_mut() {
            if let Some(tuple) = probe.next()? {
                let key = key_bytes(&tuple, probe_ords)?;
                *matches = map.get(&key).cloned().unwrap_or_default();
                *current = Some(tuple);
                *pos = 0;
                continue;
            }
            hashspill::release(ctx, *held);
            *held = 0;
            map.clear();
            *reader = None;
            *current = None;
            matches.clear();
        }
        if stack.last().is_none() {
            return Ok(None);
        }
        if stack
            .last()
            .is_some_and(|frame| frame.index >= frame.buckets.len())
        {
            stack.pop();
            continue;
        }
        let (_bucket, depth, build_path, probe_path) = {
            let frame = stack.last_mut().ok_or_else(|| internal("join"))?;
            let bucket = frame.buckets[frame.index];
            frame.index += 1;
            (
                bucket,
                frame.depth,
                frame.build.get(&bucket).cloned(),
                frame.probe.get(&bucket).cloned(),
            )
        };
        let Some(build_path) = build_path else {
            continue;
        };
        let (count, bytes) = hashspill::inspect(&build_path)?;
        if count == 0 {
            continue;
        }
        if count > 1 && bytes > hashspill::room(ctx) {
            if depth >= hashspill::DEPTH_LIMIT {
                return Err(hashspill::exhausted());
            }
            let child_build = repartition(ctx, &build_path, build_columns, depth + 1, |tuple| {
                key_bytes(tuple, build_ords)
            })?;
            let separated = child_build.len() > 1
                || keys_diverge(&build_path, build_columns, |tuple| {
                    key_bytes(tuple, build_ords)
                })?;
            if !separated {
                return Err(hashspill::exhausted());
            }
            let child_probe = match &probe_path {
                Some(path) => repartition(ctx, path, probe_columns, depth + 1, |tuple| {
                    key_bytes(tuple, probe_ords)
                })?,
                None => BTreeMap::new(),
            };
            stack.push(part_frame(depth + 1, child_build, child_probe));
            continue;
        }
        let rows = hashspill::read_tuples(&build_path, build_columns)?;
        ctx.hash_used = ctx.hash_used.saturating_add(bytes);
        *held = bytes;
        let mut grouped: HashMap<Vec<u8>, Vec<Tuple>> = HashMap::new();
        for tuple in rows {
            grouped
                .entry(key_bytes(&tuple, build_ords)?)
                .or_default()
                .push(tuple);
        }
        *map = grouped;
        *reader = match probe_path {
            Some(path) => Some(hashspill::TupleReader::open(&path, probe_columns)?),
            None => None,
        };
        matches.clear();
        *pos = 0;
        *current = None;
    }
}

fn part_frame(depth: u32, build: BTreeMap<u8, PathBuf>, probe: BTreeMap<u8, PathBuf>) -> PartFrame {
    let mut buckets: Vec<u8> = build.keys().copied().collect();
    buckets.sort_unstable();
    PartFrame {
        depth,
        build,
        probe,
        buckets,
        index: 0,
    }
}

fn held_map(rows: Vec<Held>) -> HashMap<Vec<u8>, Vec<Tuple>> {
    let mut map: HashMap<Vec<u8>, Vec<Tuple>> = HashMap::new();
    for row in rows {
        map.entry(row.key).or_default().push(row.tuple);
    }
    map
}

fn collect_keyed<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    depth: u32,
    mut key_of: impl FnMut(&Tuple) -> Result<Vec<u8>>,
) -> Result<Collected> {
    let mut rows = Vec::new();
    let mut held = 0usize;
    let mut writers: Option<BTreeMap<u8, hashspill::RunFile>> = None;
    while let Some(tuple) = step(pager, ctx, input)? {
        let key = key_of(&tuple)?;
        let encoded = encode_tuple(&tuple)?;
        let bytes = encoded.len();
        if let Some(files) = writers.as_mut() {
            write_bucket(ctx, files, hashspill::bucket(&key, depth), &tuple)?;
            continue;
        }
        if bytes <= hashspill::room(ctx) {
            remember(ctx, bytes)?;
            held = held.saturating_add(bytes);
            rows.push(Held { key, tuple, bytes });
            continue;
        }
        let mut files = BTreeMap::new();
        for row in rows.drain(..) {
            hashspill::release(ctx, row.bytes);
            write_bucket(
                ctx,
                &mut files,
                hashspill::bucket(&row.key, depth),
                &row.tuple,
            )?;
        }
        held = 0;
        write_bucket(ctx, &mut files, hashspill::bucket(&key, depth), &tuple)?;
        writers = Some(files);
    }
    match writers {
        Some(files) => Ok(Collected::Disk(finish_buckets(files))),
        None => Ok(Collected::Mem { rows, held }),
    }
}

fn write_keyed<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    depth: u32,
    mut key_of: impl FnMut(&Tuple) -> Result<Vec<u8>>,
) -> Result<BTreeMap<u8, PathBuf>> {
    let mut files = BTreeMap::new();
    while let Some(tuple) = step(pager, ctx, input)? {
        let key = key_of(&tuple)?;
        write_bucket(ctx, &mut files, hashspill::bucket(&key, depth), &tuple)?;
    }
    Ok(finish_buckets(files))
}

pub(super) fn write_bucket(
    ctx: &mut Ctx,
    files: &mut BTreeMap<u8, hashspill::RunFile>,
    bucket: u8,
    tuple: &Tuple,
) -> Result<()> {
    if !files.contains_key(&bucket) {
        files.insert(bucket, hashspill::create_run(ctx)?);
    }
    files
        .get_mut(&bucket)
        .ok_or_else(|| internal("hash run"))?
        .write_tuple(tuple)?;
    Ok(())
}

pub(super) fn finish_buckets(files: BTreeMap<u8, hashspill::RunFile>) -> BTreeMap<u8, PathBuf> {
    files
        .into_iter()
        .map(|(bucket, run)| (bucket, hashspill::finish(run)))
        .collect()
}

pub(super) fn repartition(
    ctx: &mut Ctx,
    path: &Path,
    columns: &[Layout],
    depth: u32,
    mut key_of: impl FnMut(&Tuple) -> Result<Vec<u8>>,
) -> Result<BTreeMap<u8, PathBuf>> {
    let mut reader = hashspill::TupleReader::open(path, columns)?;
    let mut files = BTreeMap::new();
    while let Some(tuple) = reader.next()? {
        let key = key_of(&tuple)?;
        write_bucket(ctx, &mut files, hashspill::bucket(&key, depth), &tuple)?;
    }
    Ok(finish_buckets(files))
}

fn pair_frame(depth: u32, left: BTreeMap<u8, PathBuf>, right: BTreeMap<u8, PathBuf>) -> PairFrame {
    let mut buckets: Vec<u8> = left.keys().copied().chain(right.keys().copied()).collect();
    buckets.sort_unstable();
    buckets.dedup();
    PairFrame {
        depth,
        left,
        right,
        buckets,
        index: 0,
    }
}

fn one_side(depth: u32, parts: BTreeMap<u8, PathBuf>) -> OneSide {
    let mut buckets: Vec<u8> = parts.keys().copied().collect();
    buckets.sort_unstable();
    OneSide {
        depth,
        parts,
        buckets,
        index: 0,
    }
}

/// Load the next partition that fits. `bytes` is charged by the caller.
fn load_bucket(
    ctx: &mut Ctx,
    stack: &mut Vec<OneSide>,
    columns: &[Layout],
    mut key_of: impl FnMut(&Tuple) -> Result<Vec<u8>>,
) -> Result<Option<(Vec<Tuple>, usize)>> {
    loop {
        if stack.is_empty() {
            return Ok(None);
        }
        if stack
            .last()
            .is_some_and(|frame| frame.index >= frame.buckets.len())
        {
            stack.pop();
            continue;
        }
        let (depth, path) = {
            let frame = stack.last_mut().ok_or_else(|| internal("hash"))?;
            let bucket = frame.buckets[frame.index];
            frame.index += 1;
            (frame.depth, frame.parts.get(&bucket).cloned())
        };
        let Some(path) = path else {
            continue;
        };
        let (count, bytes) = hashspill::inspect(&path)?;
        if count == 0 {
            continue;
        }
        if count > 1 && bytes > hashspill::room(ctx) {
            if depth >= hashspill::DEPTH_LIMIT {
                return Err(hashspill::exhausted());
            }
            let child = repartition(ctx, &path, columns, depth + 1, &mut key_of)?;
            let separated = child.len() > 1 || keys_diverge(&path, columns, &mut key_of)?;
            if !separated {
                return Err(hashspill::exhausted());
            }
            stack.push(one_side(depth + 1, child));
            continue;
        }
        let rows = hashspill::read_tuples(&path, columns)?;
        return Ok(Some((rows, bytes)));
    }
}

/// `true` when the partition holds two different keys, even if this byte matches.
pub(super) fn keys_diverge(
    path: &Path,
    columns: &[Layout],
    mut key_of: impl FnMut(&Tuple) -> Result<Vec<u8>>,
) -> Result<bool> {
    let mut reader = hashspill::TupleReader::open(path, columns)?;
    let Some(first) = reader.next()? else {
        return Ok(false);
    };
    let key = key_of(&first)?;
    while let Some(tuple) = reader.next()? {
        if key_of(&tuple)? != key {
            return Ok(true);
        }
    }
    Ok(false)
}

fn side_diverges(
    path: Option<&Path>,
    columns: &[Layout],
    key_of: impl FnMut(&Tuple) -> Result<Vec<u8>>,
) -> Result<bool> {
    match path {
        Some(path) => keys_diverge(path, columns, key_of),
        None => Ok(false),
    }
}

fn merge_join_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    left: &mut Node,
    right: &mut Node,
    on: &[(u16, u16)],
    state: &mut MergeState,
) -> Result<Option<Tuple>> {
    let shared = right_ords(on);
    loop {
        let current = std::mem::replace(state, MergeState::Done);
        match current {
            MergeState::Scan {
                left: mut left_row,
                right: mut right_row,
                primed,
            } => {
                if !primed {
                    left_row = step(pager, ctx, left)?;
                    right_row = step(pager, ctx, right)?;
                }
                match (left_row, right_row) {
                    (None, None) => *state = MergeState::Done,
                    (None, Some(_)) => *state = MergeState::DrainRight,
                    (Some(_), None) => *state = MergeState::DrainLeft,
                    (Some(left_row), Some(right_row)) => {
                        let order = cmp_join(&left_row, &right_row, on)?;
                        if order == Ordering::Less {
                            *state = MergeState::Scan {
                                left: step(pager, ctx, left)?,
                                right: Some(right_row),
                                primed: true,
                            };
                        } else if order == Ordering::Greater {
                            *state = MergeState::Scan {
                                left: Some(left_row),
                                right: step(pager, ctx, right)?,
                                primed: true,
                            };
                        } else {
                            let key = key_values(&left_row, &left_ords(on))?;
                            let (lefts, next_left) =
                                take_group(pager, ctx, left, left_row, &left_ords(on), &key)?;
                            let (rights, next_right) =
                                take_group(pager, ctx, right, right_row, &right_ords(on), &key)?;
                            *state = MergeState::Emit {
                                lefts,
                                rights,
                                li: 0,
                                ri: 0,
                                next_left,
                                next_right,
                            };
                        }
                    }
                }
            }
            MergeState::Emit {
                lefts,
                rights,
                li,
                ri,
                next_left,
                next_right,
            } => {
                if li >= lefts.len() {
                    *state = MergeState::Scan {
                        left: next_left,
                        right: next_right,
                        primed: true,
                    };
                    continue;
                }
                let tuple = joined(&lefts[li], &rights[ri], &shared)?;
                let mut next_ri = ri + 1;
                let mut next_li = li;
                if next_ri >= rights.len() {
                    next_ri = 0;
                    next_li += 1;
                }
                *state = MergeState::Emit {
                    lefts,
                    rights,
                    li,
                    ri,
                    next_left,
                    next_right,
                };
                charge(ctx)?;
                if let MergeState::Emit { li, ri, .. } = state {
                    *li = next_li;
                    *ri = next_ri;
                }
                return Ok(Some(tuple));
            }
            MergeState::DrainLeft => {
                if step(pager, ctx, left)?.is_none() {
                    *state = MergeState::Done;
                } else {
                    *state = MergeState::DrainLeft;
                }
            }
            MergeState::DrainRight => {
                if step(pager, ctx, right)?.is_none() {
                    *state = MergeState::Done;
                } else {
                    *state = MergeState::DrainRight;
                }
            }
            MergeState::Done => return Ok(None),
        }
    }
}

fn take_group<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    first: Tuple,
    ords: &[u16],
    key: &[Value],
) -> Result<(Vec<Tuple>, Option<Tuple>)> {
    let mut group = vec![first];
    loop {
        match step(pager, ctx, input)? {
            None => return Ok((group, None)),
            Some(tuple) => {
                if key_values(&tuple, ords)? == key {
                    group.push(tuple);
                } else {
                    return Ok((group, Some(tuple)));
                }
            }
        }
    }
}

fn nested_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    left: &mut Node,
    right: &mut Node,
    state: &mut NestState,
) -> Result<Option<Tuple>> {
    if state.right.is_none() {
        let mut rows = Vec::new();
        while let Some(tuple) = step(pager, ctx, right)? {
            rows.push(tuple);
        }
        state.right = Some(rows);
    }
    loop {
        if state.left.is_none() {
            match step(pager, ctx, left)? {
                None => return Ok(None),
                Some(tuple) => {
                    state.left = Some(tuple);
                    state.pos = 0;
                }
            }
        }
        let right_len = state.right.as_ref().map(Vec::len).unwrap_or(0);
        if state.pos >= right_len {
            state.left = None;
            continue;
        }
        let right_tuple = state
            .right
            .as_ref()
            .and_then(|rows| rows.get(state.pos))
            .cloned()
            .ok_or_else(|| internal("join"))?;
        let left_tuple = state.left.clone().ok_or_else(|| internal("join"))?;
        let tuple = joined(&left_tuple, &right_tuple, &[])?;
        charge(ctx)?;
        state.pos += 1;
        return Ok(Some(tuple));
    }
}

fn semi_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    outer: &mut Node,
    inner: &mut Node,
    outer_heading: &Heading,
    inner_heading: &Heading,
    on: &[(u16, u16)],
    anti: bool,
    state: &mut SemiState,
) -> Result<Option<Tuple>> {
    let outer_ords = left_ords(on);
    let inner_ords = right_ords(on);
    if matches!(state, SemiState::Start) {
        let collected = collect_keyed(pager, ctx, inner, 0, |tuple| key_bytes(tuple, &inner_ords))?;
        *state = match collected {
            Collected::Mem { rows, held } => {
                let mut keys = HashSet::new();
                for row in rows {
                    keys.insert(row.key);
                }
                SemiState::Mem { keys, held }
            }
            Collected::Disk(inner_parts) => {
                let outer_parts =
                    write_keyed(pager, ctx, outer, 0, |tuple| key_bytes(tuple, &outer_ords))?;
                SemiState::Disk {
                    stack: vec![pair_frame(0, outer_parts, inner_parts)],
                    keys: HashSet::new(),
                    held: 0,
                    reader: None,
                    outer_columns: heading_layouts(pager, outer_heading)?,
                    inner_columns: heading_layouts(pager, inner_heading)?,
                }
            }
        };
    }
    match state {
        SemiState::Start => Err(internal("semi")),
        SemiState::Mem { keys, held } => {
            while let Some(tuple) = step(pager, ctx, outer)? {
                let found = keys.contains(&key_bytes(&tuple, &outer_ords)?);
                if found != anti {
                    charge(ctx)?;
                    return Ok(Some(tuple));
                }
            }
            hashspill::release(ctx, *held);
            *held = 0;
            Ok(None)
        }
        SemiState::Disk {
            stack,
            keys,
            held,
            reader,
            outer_columns,
            inner_columns,
        } => semi_disk_next(
            ctx,
            stack,
            keys,
            held,
            reader,
            outer_columns,
            inner_columns,
            &outer_ords,
            &inner_ords,
            anti,
        ),
    }
}

fn semi_disk_next(
    ctx: &mut Ctx,
    stack: &mut Vec<PairFrame>,
    keys: &mut HashSet<Vec<u8>>,
    held: &mut usize,
    reader: &mut Option<hashspill::TupleReader>,
    outer_columns: &[Layout],
    inner_columns: &[Layout],
    outer_ords: &[u16],
    inner_ords: &[u16],
    anti: bool,
) -> Result<Option<Tuple>> {
    loop {
        if let Some(probe) = reader.as_mut() {
            if let Some(tuple) = probe.next()? {
                let found = keys.contains(&key_bytes(&tuple, outer_ords)?);
                if found != anti {
                    charge(ctx)?;
                    return Ok(Some(tuple));
                }
                continue;
            }
            hashspill::release(ctx, *held);
            *held = 0;
            keys.clear();
            *reader = None;
        }
        if stack.last().is_none() {
            return Ok(None);
        }
        if stack
            .last()
            .is_some_and(|frame| frame.index >= frame.buckets.len())
        {
            stack.pop();
            continue;
        }
        let (depth, outer_path, inner_path) = {
            let frame = stack.last_mut().ok_or_else(|| internal("semi"))?;
            let bucket = frame.buckets[frame.index];
            frame.index += 1;
            (
                frame.depth,
                frame.left.get(&bucket).cloned(),
                frame.right.get(&bucket).cloned(),
            )
        };
        let Some(outer_path) = outer_path else {
            continue;
        };
        let (count, bytes) = match &inner_path {
            Some(path) => hashspill::inspect(path)?,
            None => (0, 0),
        };
        if count > 1 && bytes > hashspill::room(ctx) {
            if depth >= hashspill::DEPTH_LIMIT {
                return Err(hashspill::exhausted());
            }
            let child_inner = match &inner_path {
                Some(path) => repartition(ctx, path, inner_columns, depth + 1, |tuple| {
                    key_bytes(tuple, inner_ords)
                })?,
                None => BTreeMap::new(),
            };
            let inner_separated = match &inner_path {
                Some(path) => {
                    child_inner.len() > 1
                        || keys_diverge(path, inner_columns, |tuple| key_bytes(tuple, inner_ords))?
                }
                None => true,
            };
            if !inner_separated {
                return Err(hashspill::exhausted());
            }
            let child_outer = repartition(ctx, &outer_path, outer_columns, depth + 1, |tuple| {
                key_bytes(tuple, outer_ords)
            })?;
            stack.push(pair_frame(depth + 1, child_outer, child_inner));
            continue;
        }
        if let Some(path) = inner_path {
            let rows = hashspill::read_tuples(&path, inner_columns)?;
            ctx.hash_used = ctx.hash_used.saturating_add(bytes);
            *held = bytes;
            for tuple in rows {
                keys.insert(key_bytes(&tuple, inner_ords)?);
            }
        }
        *reader = Some(hashspill::TupleReader::open(&outer_path, outer_columns)?);
    }
}

fn index_join_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    outer: &mut Node,
    probe: IndexProbe<'_>,
    state: &mut IndexState,
) -> Result<Option<Tuple>> {
    loop {
        if state.outer.is_none() || state.pos >= state.matches.len() {
            let Some(tuple) = step(pager, ctx, outer)? else {
                return Ok(None);
            };
            let values = outer_values(ctx, &tuple, probe.key)?;
            let matches = index_matches(pager, ctx, probe.rel, probe.index, &values, probe.lookup)?;
            state.outer = Some(tuple);
            state.matches = matches;
            state.pos = 0;
        }
        if state.pos >= state.matches.len() {
            state.outer = None;
            continue;
        }
        let outer_tuple = state.outer.clone().ok_or_else(|| internal("join"))?;
        let inner_tuple = state.matches[state.pos].clone();
        let tuple = if probe.outer_is_left {
            joined(&outer_tuple, &inner_tuple, probe.shared_right)?
        } else {
            joined(&inner_tuple, &outer_tuple, probe.shared_right)?
        };
        charge(ctx)?;
        state.pos += 1;
        return Ok(Some(tuple));
    }
}

fn index_semi_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    outer: &mut Node,
    probe: IndexProbe<'_>,
    anti: bool,
) -> Result<Option<Tuple>> {
    while let Some(tuple) = step(pager, ctx, outer)? {
        let values = outer_values(ctx, &tuple, probe.key)?;
        let matches = index_matches(pager, ctx, probe.rel, probe.index, &values, probe.lookup)?;
        if !matches.is_empty() != anti {
            charge(ctx)?;
            return Ok(Some(tuple));
        }
    }
    Ok(None)
}

fn set_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    left: &mut Node,
    right: &mut Node,
    spec: SetSpec<'_>,
    state: &mut SetState,
) -> Result<Option<Tuple>> {
    loop {
        let current = std::mem::replace(state, SetState::Done);
        match current {
            SetState::Build => {
                let collected = collect_keyed(pager, ctx, right, 0, |tuple| {
                    let aligned = align(spec.right_heading, tuple, spec.left_heading)?;
                    encode_tuple_key(aligned.values())
                })?;
                *state = match collected {
                    Collected::Mem { rows, held } => {
                        hashspill::release(ctx, held);
                        match absorb_right(ctx, spec, &rows)? {
                            RightBuild::Mem { keys, extra, held } => SetState::Left {
                                seen: HashSet::new(),
                                right: keys,
                                extra,
                                held,
                                seen_bytes: 0,
                            },
                            RightBuild::Disk(parts) => {
                                disk_set_state(pager, ctx, left, spec, parts)?
                            }
                        }
                    }
                    Collected::Disk(parts) => disk_set_state(pager, ctx, left, spec, parts)?,
                };
            }
            SetState::Left {
                mut seen,
                right,
                extra,
                held,
                mut seen_bytes,
            } => {
                if let Some(tuple) = step(pager, ctx, left)? {
                    let key = encode_tuple_key(tuple.values())?;
                    let fresh = seen.insert(key.clone());
                    if fresh {
                        remember(ctx, key.len())?;
                        seen_bytes = seen_bytes.saturating_add(key.len());
                    }
                    let keep = match spec.op {
                        SetKind::Union => fresh,
                        SetKind::Minus => fresh && !right.contains(&key),
                        SetKind::Intersect => fresh && right.contains(&key),
                    };
                    *state = SetState::Left {
                        seen,
                        right,
                        extra,
                        held,
                        seen_bytes,
                    };
                    if keep {
                        charge(ctx)?;
                        return Ok(Some(tuple));
                    }
                } else if matches!(spec.op, SetKind::Union) {
                    *state = SetState::Extra {
                        seen,
                        rows: extra,
                        pos: 0,
                        held: held.saturating_add(seen_bytes),
                    };
                } else {
                    hashspill::release(ctx, held.saturating_add(seen_bytes));
                    *state = SetState::Done;
                }
            }
            SetState::Extra {
                seen,
                rows,
                pos,
                held,
            } => {
                if pos >= rows.len() {
                    hashspill::release(ctx, held);
                    *state = SetState::Done;
                    return Ok(None);
                }
                let tuple = rows[pos].clone();
                let key = encode_tuple_key(tuple.values())?;
                let fresh = !seen.contains(&key);
                *state = SetState::Extra {
                    seen,
                    rows,
                    pos: pos + 1,
                    held,
                };
                if fresh {
                    charge(ctx)?;
                    return Ok(Some(tuple));
                }
            }
            SetState::Disk {
                mut stack,
                left_columns,
                right_columns,
                mut pending,
                mut pos,
            } => {
                match set_disk_step(
                    ctx,
                    spec,
                    &mut stack,
                    &left_columns,
                    &right_columns,
                    &mut pending,
                    &mut pos,
                )? {
                    Some(tuple) => {
                        *state = SetState::Disk {
                            stack,
                            left_columns,
                            right_columns,
                            pending,
                            pos,
                        };
                        return Ok(Some(tuple));
                    }
                    None => {
                        *state = SetState::Done;
                        return Ok(None);
                    }
                }
            }
            SetState::Done => return Ok(None),
        }
    }
}

enum RightBuild {
    Mem {
        keys: HashSet<Vec<u8>>,
        extra: Vec<Tuple>,
        held: usize,
    },
    Disk(BTreeMap<u8, PathBuf>),
}

fn absorb_right(ctx: &mut Ctx, spec: SetSpec<'_>, rows: &[Held]) -> Result<RightBuild> {
    let mut keys = HashSet::new();
    let mut extra = Vec::new();
    let mut held = 0usize;
    for row in rows {
        let aligned = align(spec.right_heading, &row.tuple, spec.left_heading)?;
        let key = encode_tuple_key(aligned.values())?;
        if !keys.insert(key.clone()) {
            continue;
        }
        let mut bytes = key.len();
        if matches!(spec.op, SetKind::Union) {
            bytes = bytes.saturating_add(encode_tuple(&aligned)?.len());
        }
        if ctx.hash_used.saturating_add(bytes) > ctx.hash_memory {
            hashspill::release(ctx, held);
            return Ok(RightBuild::Disk(spill_right(ctx, spec, rows)?));
        }
        remember(ctx, bytes)?;
        held = held.saturating_add(bytes);
        if matches!(spec.op, SetKind::Union) {
            extra.push(aligned);
        }
    }
    Ok(RightBuild::Mem { keys, extra, held })
}

fn spill_right(ctx: &mut Ctx, spec: SetSpec<'_>, rows: &[Held]) -> Result<BTreeMap<u8, PathBuf>> {
    let mut files = BTreeMap::new();
    for row in rows {
        let aligned = align(spec.right_heading, &row.tuple, spec.left_heading)?;
        let key = encode_tuple_key(aligned.values())?;
        write_bucket(ctx, &mut files, hashspill::bucket(&key, 0), &row.tuple)?;
    }
    Ok(finish_buckets(files))
}

fn disk_set_state<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    left: &mut Node,
    spec: SetSpec<'_>,
    right_parts: BTreeMap<u8, PathBuf>,
) -> Result<SetState> {
    let left_parts = write_keyed(pager, ctx, left, 0, |tuple| {
        encode_tuple_key(tuple.values())
    })?;
    Ok(SetState::Disk {
        stack: vec![pair_frame(0, left_parts, right_parts)],
        left_columns: heading_layouts(pager, spec.left_heading)?,
        right_columns: heading_layouts(pager, spec.right_heading)?,
        pending: Vec::new(),
        pos: 0,
    })
}

fn set_disk_step(
    ctx: &mut Ctx,
    spec: SetSpec<'_>,
    stack: &mut Vec<PairFrame>,
    left_columns: &[Layout],
    right_columns: &[Layout],
    pending: &mut Vec<Tuple>,
    pos: &mut usize,
) -> Result<Option<Tuple>> {
    loop {
        if *pos < pending.len() {
            let tuple = pending[*pos].clone();
            *pos += 1;
            charge(ctx)?;
            return Ok(Some(tuple));
        }
        pending.clear();
        *pos = 0;
        let Some(batch) = next_set_batch(ctx, spec, stack, left_columns, right_columns)? else {
            return Ok(None);
        };
        *pending = batch;
    }
}

fn next_set_batch(
    ctx: &mut Ctx,
    spec: SetSpec<'_>,
    stack: &mut Vec<PairFrame>,
    left_columns: &[Layout],
    right_columns: &[Layout],
) -> Result<Option<Vec<Tuple>>> {
    loop {
        if stack.is_empty() {
            return Ok(None);
        }
        if stack
            .last()
            .is_some_and(|frame| frame.index >= frame.buckets.len())
        {
            stack.pop();
            continue;
        }
        let (depth, left_path, right_path) = {
            let frame = stack.last_mut().ok_or_else(|| internal("set"))?;
            let bucket = frame.buckets[frame.index];
            frame.index += 1;
            (
                frame.depth,
                frame.left.get(&bucket).cloned(),
                frame.right.get(&bucket).cloned(),
            )
        };
        let (left_count, left_bytes) = inspect_path(left_path.as_deref())?;
        let (right_count, right_bytes) = inspect_path(right_path.as_deref())?;
        if left_count == 0 && right_count == 0 {
            continue;
        }
        let bytes = left_bytes.saturating_add(right_bytes);
        let multi = left_count > 1 || right_count > 1;
        if multi && bytes > hashspill::room(ctx) {
            if depth >= hashspill::DEPTH_LIMIT {
                return collapsed_set(
                    spec,
                    left_path.as_deref(),
                    right_path.as_deref(),
                    left_columns,
                    right_columns,
                )
                .map(Some);
            }
            let child_left = match &left_path {
                Some(path) => repartition(ctx, path, left_columns, depth + 1, |tuple| {
                    encode_tuple_key(tuple.values())
                })?,
                None => BTreeMap::new(),
            };
            let child_right = match &right_path {
                Some(path) => repartition(ctx, path, right_columns, depth + 1, |tuple| {
                    let aligned = align(spec.right_heading, tuple, spec.left_heading)?;
                    encode_tuple_key(aligned.values())
                })?,
                None => BTreeMap::new(),
            };
            let diverges = side_diverges(left_path.as_deref(), left_columns, |tuple| {
                encode_tuple_key(tuple.values())
            })? || side_diverges(right_path.as_deref(), right_columns, |tuple| {
                let aligned = align(spec.right_heading, tuple, spec.left_heading)?;
                encode_tuple_key(aligned.values())
            })?;
            if child_left.len() > 1 || child_right.len() > 1 || diverges {
                stack.push(pair_frame(depth + 1, child_left, child_right));
                continue;
            }
            return collapsed_set(
                spec,
                left_path.as_deref(),
                right_path.as_deref(),
                left_columns,
                right_columns,
            )
            .map(Some);
        }
        ctx.hash_used = ctx.hash_used.saturating_add(bytes);
        let left_rows = read_path(left_path.as_deref(), left_columns)?;
        let right_rows = read_path(right_path.as_deref(), right_columns)?;
        let out = set_rows(spec, &left_rows, &right_rows)?;
        hashspill::release(ctx, bytes);
        return Ok(Some(out));
    }
}

/// A bucket that cannot split is one set element, or an error when two keys remain.
fn collapsed_set(
    spec: SetSpec<'_>,
    left_path: Option<&Path>,
    right_path: Option<&Path>,
    left_columns: &[Layout],
    right_columns: &[Layout],
) -> Result<Vec<Tuple>> {
    let left_rows = collapse_side(left_path, left_columns, |tuple| {
        encode_tuple_key(tuple.values())
    })?;
    let right_rows = collapse_side(right_path, right_columns, |tuple| {
        let aligned = align(spec.right_heading, tuple, spec.left_heading)?;
        encode_tuple_key(aligned.values())
    })?;
    set_rows(spec, &left_rows, &right_rows)
}

fn collapse_side(
    path: Option<&Path>,
    columns: &[Layout],
    mut key_of: impl FnMut(&Tuple) -> Result<Vec<u8>>,
) -> Result<Vec<Tuple>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let mut reader = hashspill::TupleReader::open(path, columns)?;
    let Some(first) = reader.next()? else {
        return Ok(Vec::new());
    };
    let key = key_of(&first)?;
    while let Some(tuple) = reader.next()? {
        if key_of(&tuple)? != key {
            return Err(hashspill::exhausted());
        }
    }
    Ok(vec![first])
}

fn inspect_path(path: Option<&Path>) -> Result<(usize, usize)> {
    match path {
        Some(path) => hashspill::inspect(path),
        None => Ok((0, 0)),
    }
}

fn read_path(path: Option<&Path>, columns: &[Layout]) -> Result<Vec<Tuple>> {
    match path {
        Some(path) => hashspill::read_tuples(path, columns),
        None => Ok(Vec::new()),
    }
}

fn set_rows(spec: SetSpec<'_>, left_rows: &[Tuple], right_rows: &[Tuple]) -> Result<Vec<Tuple>> {
    let mut right_keys = HashSet::new();
    let mut extra = Vec::new();
    for tuple in right_rows {
        let aligned = align(spec.right_heading, tuple, spec.left_heading)?;
        let key = encode_tuple_key(aligned.values())?;
        if right_keys.insert(key) && matches!(spec.op, SetKind::Union) {
            extra.push(aligned);
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tuple in left_rows {
        let key = encode_tuple_key(tuple.values())?;
        if !seen.insert(key.clone()) {
            continue;
        }
        let keep = match spec.op {
            SetKind::Union => true,
            SetKind::Minus => !right_keys.contains(&key),
            SetKind::Intersect => right_keys.contains(&key),
        };
        if keep {
            out.push(tuple.clone());
        }
    }
    if matches!(spec.op, SetKind::Union) {
        for tuple in extra {
            let key = encode_tuple_key(tuple.values())?;
            if seen.insert(key) {
                out.push(tuple);
            }
        }
    }
    Ok(out)
}

fn index_matches<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    rel: RelId,
    index: u32,
    values: &[Value],
    lookup: bool,
) -> Result<Vec<Tuple>> {
    let encoded = encode_tuple_key(values)?;
    let rel = stored(ctx, rel)?;
    let index = index_of(&rel, index)?;
    if lookup {
        let Some(payload) = btree::get(pager, index.root, &encoded)? else {
            return Ok(Vec::new());
        };
        let tuple = tuple_from(&rel, index.clustered, pager, &payload)?;
        charge(ctx)?;
        return Ok(vec![tuple]);
    }
    let mut range = btree::open_range(
        pager,
        index.root,
        Some(&encoded),
        true,
        Some(&encoded),
        true,
    )?;
    let mut rows = Vec::new();
    while let Some((_key, payload)) = range.next(pager)? {
        let tuple = tuple_from(&rel, index.clustered, pager, &payload)?;
        charge(ctx)?;
        rows.push(tuple);
    }
    Ok(rows)
}

fn outer_values(ctx: &mut Ctx, tuple: &Tuple, key: &[BoundScalar]) -> Result<Vec<Value>> {
    let mut values = Vec::with_capacity(key.len());
    for scalar in key {
        match scalar {
            BoundScalar::Attr(AttrRef { input: 0, ordinal }) => {
                values.push(slot(tuple, *ordinal)?.clone());
            }
            other => values.push(eval_scalar(&mut ctx.types, &ctx.params, other)?),
        }
    }
    Ok(values)
}

fn shared_right(outer_is_left: bool, inner_attrs: &[u16], key: &[BoundScalar]) -> Vec<u16> {
    if outer_is_left {
        return inner_attrs.to_vec();
    }
    key.iter()
        .filter_map(|scalar| match scalar {
            BoundScalar::Attr(AttrRef { ordinal, .. }) => Some(*ordinal),
            _ => None,
        })
        .collect()
}

fn joined(left: &Tuple, right: &Tuple, shared_right: &[u16]) -> Result<Tuple> {
    let mut values = left.values().to_vec();
    for (index, value) in right.values().iter().enumerate() {
        let ord = u16::try_from(index).map_err(|_| internal("ordinal"))?;
        if shared_right.contains(&ord) {
            continue;
        }
        values.push(value.clone());
    }
    Ok(Tuple::new(values))
}

fn align(from: &Heading, tuple: &Tuple, to: &Heading) -> Result<Tuple> {
    let mut values = Vec::with_capacity(to.len());
    for attr in to.attrs() {
        let source = from.get(&attr.name).ok_or_else(|| internal("heading"))?;
        values.push(slot(tuple, source.ordinal)?.clone());
    }
    Ok(Tuple::new(values))
}

fn left_ords(on: &[(u16, u16)]) -> Vec<u16> {
    on.iter().map(|(ord, _)| *ord).collect()
}

fn right_ords(on: &[(u16, u16)]) -> Vec<u16> {
    on.iter().map(|(_, ord)| *ord).collect()
}

fn key_values(tuple: &Tuple, ords: &[u16]) -> Result<Vec<Value>> {
    let mut values = Vec::with_capacity(ords.len());
    for ord in ords {
        values.push(slot(tuple, *ord)?.clone());
    }
    Ok(values)
}

fn key_bytes(tuple: &Tuple, ords: &[u16]) -> Result<Vec<u8>> {
    encode_tuple_key(&key_values(tuple, ords)?)
}

fn cmp_join(left: &Tuple, right: &Tuple, on: &[(u16, u16)]) -> Result<Ordering> {
    for &(left_ord, right_ord) in on {
        let order = slot(left, left_ord)?.cmp(slot(right, right_ord)?);
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

pub(super) fn slot(tuple: &Tuple, ord: u16) -> Result<&Value> {
    tuple
        .values()
        .get(usize::from(ord))
        .ok_or_else(|| internal("ordinal"))
}

pub(super) fn remember(ctx: &mut Ctx, bytes: usize) -> Result<()> {
    let used = ctx.hash_used.saturating_add(bytes);
    if used > ctx.hash_memory {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::Memory),
            "hash memory is exhausted",
        ));
    }
    ctx.hash_used = used;
    Ok(())
}

#[derive(Clone, Copy)]
struct AggSpec<'a> {
    input_heading: &'a Heading,
    group: &'a [u16],
    aggs: &'a [BoundAgg],
    agg_types: &'a [TypeRef],
}

fn aggregate_node(
    heading: &Heading,
    input: &PhysOp,
    group: &[u16],
    aggs: &[BoundAgg],
    stream: bool,
) -> Result<Node> {
    let agg_types: Vec<TypeRef> = heading
        .attrs()
        .iter()
        .skip(group.len())
        .map(|attr| attr.ty.clone())
        .collect();
    if agg_types.len() != aggs.len() {
        return Err(internal("aggregate"));
    }
    Ok(Node::Aggregate {
        input_heading: input.heading.clone(),
        group: group.to_vec(),
        aggs: aggs.to_vec(),
        agg_types,
        stream,
        input: Box::new(build(input)?),
        state: Box::new(AggState {
            ready: false,
            groups: Vec::new(),
            pos: 0,
            buf: Vec::new(),
            key: None,
            pending: None,
            saw: false,
            done: false,
            held: 0,
            spill: None,
        }),
    })
}

fn extend_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    heading: &Heading,
    items: &[BoundScalar],
) -> Result<Option<Tuple>> {
    let Some(tuple) = step(pager, ctx, input)? else {
        return Ok(None);
    };
    let mut values = tuple.values().to_vec();
    for item in items {
        let value = if reads_stored_scalar(item) {
            with_store(pager, ctx, |types, params, host| {
                eval_scalar_hosted(types, params, heading, &tuple, item, host)
            })?
        } else {
            eval_extend_item(&mut ctx.types, &ctx.params, heading, &tuple, item)?
        };
        values.push(value);
    }
    Ok(Some(Tuple::new(values)))
}

fn group_node(input: &PhysOp, cols: &[u16]) -> Result<Node> {
    Ok(Node::Group {
        input_heading: input.heading.clone(),
        nested: heading_ords(&input.heading, cols)?,
        keep: keep_ords(&input.heading, cols),
        cols: cols.to_vec(),
        input: Box::new(build(input)?),
        state: Box::new(GroupState {
            ready: false,
            groups: Vec::new(),
            pos: 0,
            pending: None,
            held: 0,
            spill: None,
        }),
    })
}

fn ungroup_node(input: &PhysOp, attr: u16) -> Result<Node> {
    let (name, nested) = nested_type(&input.heading, attr, true)?;
    Ok(Node::Ungroup {
        name,
        nested,
        attr,
        input: Box::new(build(input)?),
        state: Box::new(UngroupState {
            outer: None,
            inner: Vec::new(),
            pos: 0,
        }),
    })
}

fn group_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    input_heading: &Heading,
    cols: &[u16],
    nested: &Heading,
    keep: &[u16],
    state: &mut GroupState,
) -> Result<Option<Tuple>> {
    if !state.ready && state.spill.is_none() {
        let collected = collect_keyed(pager, ctx, input, 0, |tuple| key_bytes(tuple, keep))?;
        match collected {
            Collected::Mem { rows, held } => {
                let mut map: HashMap<Vec<u8>, (Tuple, Vec<Tuple>)> = HashMap::new();
                for row in rows {
                    let key_tuple = Tuple::new(key_values(&row.tuple, keep)?);
                    map.entry(row.key)
                        .or_insert((key_tuple, Vec::new()))
                        .1
                        .push(row.tuple);
                }
                state.groups = if map.is_empty() && keep.is_empty() {
                    vec![(Tuple::new(Vec::new()), Vec::new())]
                } else {
                    map.into_values().collect()
                };
                state.held = held;
                state.ready = true;
                state.pos = 0;
            }
            Collected::Disk(parts) => {
                state.spill = Some(SpillSource {
                    stack: vec![one_side(0, parts)],
                    columns: heading_layouts(pager, input_heading)?,
                    pending: Vec::new(),
                    pos: 0,
                });
                state.ready = true;
            }
        }
    }
    if state.spill.is_some() {
        return spill_group_next(ctx, cols, nested, keep, state);
    }
    loop {
        if state.pending.is_some() {
            charge(ctx)?;
            state.pos += 1;
            return Ok(state.pending.take());
        }
        if state.pos >= state.groups.len() {
            hashspill::release(ctx, state.held);
            state.held = 0;
            return Ok(None);
        }
        state.pending = Some(emit_group(cols, nested, &state.groups[state.pos])?);
    }
}

fn spill_group_next(
    ctx: &mut Ctx,
    cols: &[u16],
    nested: &Heading,
    keep: &[u16],
    state: &mut GroupState,
) -> Result<Option<Tuple>> {
    loop {
        let ready = {
            let spill = state.spill.as_ref().ok_or_else(|| internal("group"))?;
            spill.pos < spill.pending.len()
        };
        if ready {
            let spill = state.spill.as_mut().ok_or_else(|| internal("group"))?;
            let tuple = spill.pending[spill.pos].clone();
            spill.pos += 1;
            charge(ctx)?;
            return Ok(Some(tuple));
        }
        let columns = state
            .spill
            .as_ref()
            .ok_or_else(|| internal("group"))?
            .columns
            .clone();
        let loaded = {
            let spill = state.spill.as_mut().ok_or_else(|| internal("group"))?;
            load_bucket(ctx, &mut spill.stack, &columns, |tuple| {
                key_bytes(tuple, keep)
            })?
        };
        let Some((rows, bytes)) = loaded else {
            return Ok(None);
        };
        ctx.hash_used = ctx.hash_used.saturating_add(bytes);
        let mut map: HashMap<Vec<u8>, (Tuple, Vec<Tuple>)> = HashMap::new();
        for tuple in rows {
            let key = key_bytes(&tuple, keep)?;
            let key_tuple = Tuple::new(key_values(&tuple, keep)?);
            map.entry(key)
                .or_insert((key_tuple, Vec::new()))
                .1
                .push(tuple);
        }
        let mut pending = Vec::new();
        for group in map.into_values() {
            pending.push(emit_group(cols, nested, &group)?);
        }
        hashspill::release(ctx, bytes);
        let spill = state.spill.as_mut().ok_or_else(|| internal("group"))?;
        spill.pending = pending;
        spill.pos = 0;
    }
}

fn emit_group(cols: &[u16], nested: &Heading, group: &(Tuple, Vec<Tuple>)) -> Result<Tuple> {
    let (key, members) = group;
    let mut nested_rows = Vec::with_capacity(members.len());
    for tuple in members {
        nested_rows.push(Tuple::new(key_values(tuple, cols)?));
    }
    let value = Value::Relation(RelationValue::try_new(nested.clone(), nested_rows)?);
    check_nesting(&value)?;
    let mut values = key.values().to_vec();
    values.push(value);
    Ok(Tuple::new(values))
}

fn wrap_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    cols: &[u16],
    keep: &[u16],
) -> Result<Option<Tuple>> {
    let Some(tuple) = step(pager, ctx, input)? else {
        return Ok(None);
    };
    let mut values = key_values(&tuple, keep)?;
    let wrapped = Value::Tuple(Tuple::new(key_values(&tuple, cols)?));
    check_nesting(&wrapped)?;
    values.push(wrapped);
    Ok(Some(Tuple::new(values)))
}

fn ungroup_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    attr: u16,
    name: &Ident,
    nested: &Heading,
    state: &mut UngroupState,
) -> Result<Option<Tuple>> {
    loop {
        if state.pos < state.inner.len() {
            let outer = state.outer.as_ref().ok_or_else(|| internal("ungroup"))?;
            let tuple = splice(outer, usize::from(attr), &state.inner[state.pos])?;
            charge(ctx)?;
            state.pos += 1;
            return Ok(Some(tuple));
        }
        let Some(tuple) = step(pager, ctx, input)? else {
            return Ok(None);
        };
        let Value::Relation(inner) = slot(&tuple, attr)? else {
            return Err(Error::type_error(format!(
                "`{name}` is not a relation value"
            )));
        };
        if inner.heading() != nested {
            return Err(Error::type_error(format!(
                "`{name}` relation heading does not match its type"
            )));
        }
        let mut rows = Vec::new();
        for nested_tuple in inner.iter() {
            rows.push(align(inner.heading(), nested_tuple, nested)?);
        }
        if rows.is_empty() {
            continue;
        }
        state.outer = Some(tuple);
        state.inner = rows;
        state.pos = 0;
    }
}

fn unwrap_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    attr: u16,
    name: &Ident,
    width: usize,
) -> Result<Option<Tuple>> {
    let Some(tuple) = step(pager, ctx, input)? else {
        return Ok(None);
    };
    let Value::Tuple(inner) = slot(&tuple, attr)? else {
        return Err(Error::type_error(format!("`{name}` is not a tuple value")));
    };
    if inner.len() != width {
        return Err(Error::type_error(format!(
            "`{name}` tuple width does not match its type"
        )));
    }
    Ok(Some(splice(&tuple, usize::from(attr), inner)?))
}

fn materialize_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    body: &mut Node,
    heading: &Heading,
    slot: u16,
    state: &mut MatState,
) -> Result<Option<Tuple>> {
    if !state.started {
        while let Some(tuple) = step(pager, ctx, input)? {
            state.rows.push(tuple);
        }
        let relation = RelationValue::try_new(heading.clone(), std::mem::take(&mut state.rows))?;
        let index = usize::from(slot);
        if ctx.withs.len() <= index {
            ctx.withs.resize_with(index + 1, || None);
        }
        ctx.withs[index] = Some(relation);
        state.started = true;
    }
    step(pager, ctx, body)
}

fn with_read_next(
    ctx: &Ctx,
    slot: u16,
    rows: &mut Option<Vec<Tuple>>,
    pos: &mut usize,
) -> Result<Option<Tuple>> {
    if rows.is_none() {
        let relation = ctx
            .withs
            .get(usize::from(slot))
            .and_then(Option::as_ref)
            .ok_or_else(|| internal("with"))?;
        *rows = Some(relation.iter().cloned().collect());
    }
    let stored = rows.as_ref().ok_or_else(|| internal("with"))?;
    if *pos >= stored.len() {
        return Ok(None);
    }
    let tuple = stored[*pos].clone();
    *pos += 1;
    Ok(Some(tuple))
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
            return Err(Error::type_error(format!(
                "`{}` is not a {} value",
                attr.name,
                if relation { "relation" } else { "tuple" }
            )));
        }
    };
    Ok((attr.name.clone(), nested))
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

fn stream_agg_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    spec: AggSpec<'_>,
    state: &mut AggState,
) -> Result<Option<Tuple>> {
    loop {
        if state.pending.is_some() {
            charge(ctx)?;
            return Ok(state.pending.take());
        }
        if state.done {
            return Ok(None);
        }
        match step(pager, ctx, input)? {
            Some(tuple) => push_stream_tuple(pager, ctx, spec, state, tuple)?,
            None => finish_stream(pager, ctx, spec, state)?,
        }
    }
}

fn push_stream_tuple<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    spec: AggSpec<'_>,
    state: &mut AggState,
    tuple: Tuple,
) -> Result<()> {
    let key = key_values(&tuple, spec.group)?;
    let same = state.key.as_ref() == Some(&key);
    if state.buf.is_empty() || same {
        remember(ctx, encode_tuple(&tuple)?.len())?;
        if state.buf.is_empty() {
            state.key = Some(key);
        }
        state.saw = true;
        state.buf.push(tuple);
        return Ok(());
    }
    let finished = finish_group(pager, ctx, spec, &state.buf)?;
    remember(ctx, encode_tuple(&tuple)?.len())?;
    state.buf.clear();
    state.buf.push(tuple);
    state.key = Some(key);
    state.saw = true;
    state.pending = Some(finished);
    Ok(())
}

fn finish_stream<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    spec: AggSpec<'_>,
    state: &mut AggState,
) -> Result<()> {
    if !state.buf.is_empty() {
        let finished = finish_group(pager, ctx, spec, &state.buf)?;
        state.buf.clear();
        state.done = true;
        state.pending = Some(finished);
    } else if spec.group.is_empty() && !state.saw {
        let finished = finish_group(pager, ctx, spec, &[])?;
        state.done = true;
        state.pending = Some(finished);
    } else {
        state.done = true;
    }
    Ok(())
}

fn hash_agg_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    spec: AggSpec<'_>,
    state: &mut AggState,
) -> Result<Option<Tuple>> {
    if !state.ready && state.spill.is_none() {
        let collected = collect_keyed(pager, ctx, input, 0, |tuple| key_bytes(tuple, spec.group))?;
        match collected {
            Collected::Mem { rows, held } => {
                let mut map: HashMap<Vec<u8>, Vec<Tuple>> = HashMap::new();
                for row in rows {
                    map.entry(row.key).or_default().push(row.tuple);
                }
                state.groups = if map.is_empty() && spec.group.is_empty() {
                    vec![Vec::new()]
                } else {
                    map.into_values().collect()
                };
                state.held = held;
                state.ready = true;
                state.pos = 0;
            }
            Collected::Disk(parts) => {
                state.spill = Some(SpillSource {
                    stack: vec![one_side(0, parts)],
                    columns: heading_layouts(pager, spec.input_heading)?,
                    pending: Vec::new(),
                    pos: 0,
                });
                state.ready = true;
            }
        }
    }
    if state.spill.is_some() {
        return spill_agg_next(pager, ctx, spec, state);
    }
    loop {
        if state.pending.is_some() {
            charge(ctx)?;
            state.pos += 1;
            return Ok(state.pending.take());
        }
        if state.pos >= state.groups.len() {
            hashspill::release(ctx, state.held);
            state.held = 0;
            return Ok(None);
        }
        let finished = finish_group(pager, ctx, spec, &state.groups[state.pos])?;
        state.pending = Some(finished);
    }
}

fn spill_agg_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    spec: AggSpec<'_>,
    state: &mut AggState,
) -> Result<Option<Tuple>> {
    loop {
        let ready = {
            let spill = state.spill.as_ref().ok_or_else(|| internal("aggregate"))?;
            spill.pos < spill.pending.len()
        };
        if ready {
            let spill = state.spill.as_mut().ok_or_else(|| internal("aggregate"))?;
            let tuple = spill.pending[spill.pos].clone();
            spill.pos += 1;
            charge(ctx)?;
            return Ok(Some(tuple));
        }
        let columns = state
            .spill
            .as_ref()
            .ok_or_else(|| internal("aggregate"))?
            .columns
            .clone();
        let loaded = {
            let spill = state.spill.as_mut().ok_or_else(|| internal("aggregate"))?;
            load_bucket(ctx, &mut spill.stack, &columns, |tuple| {
                key_bytes(tuple, spec.group)
            })?
        };
        let Some((rows, bytes)) = loaded else {
            return Ok(None);
        };
        ctx.hash_used = ctx.hash_used.saturating_add(bytes);
        let mut map: HashMap<Vec<u8>, Vec<Tuple>> = HashMap::new();
        for tuple in rows {
            map.entry(key_bytes(&tuple, spec.group)?)
                .or_default()
                .push(tuple);
        }
        let mut pending = Vec::new();
        for members in map.into_values() {
            pending.push(finish_group(pager, ctx, spec, &members)?);
        }
        hashspill::release(ctx, bytes);
        let spill = state.spill.as_mut().ok_or_else(|| internal("aggregate"))?;
        spill.pending = pending;
        spill.pos = 0;
    }
}

fn finish_group<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    spec: AggSpec<'_>,
    members: &[Tuple],
) -> Result<Tuple> {
    let mut values = match members.first() {
        Some(first) => key_values(first, spec.group)?,
        None => Vec::new(),
    };
    let hosted = reads_stored_agg(spec.aggs);
    for (agg, ty) in spec.aggs.iter().zip(spec.agg_types) {
        let value = if hosted {
            with_store(pager, ctx, |types, params, host| {
                eval_aggregate_hosted(types, params, spec.input_heading, agg, ty, members, host)
            })?
        } else {
            eval_group_aggregate(
                &mut ctx.types,
                &ctx.params,
                spec.input_heading,
                agg,
                ty,
                members,
            )?
        };
        values.push(value);
    }
    Ok(Tuple::new(values))
}

fn sort_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    keys: &[u16],
    heading: &Heading,
    state: &mut SortState,
) -> Result<Option<Tuple>> {
    if let SortState::Pending = state {
        *state = assemble_sort(pager, ctx, input, keys, heading)?;
    }
    match state {
        SortState::Memory { rows, pos } => {
            if *pos >= rows.len() {
                return Ok(None);
            }
            let tuple = rows[*pos].clone();
            *pos += 1;
            Ok(Some(tuple))
        }
        SortState::Merge(merge) => merge_next(merge, keys),
        SortState::Pending => Err(internal("sort")),
    }
}

fn assemble_sort<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    keys: &[u16],
    heading: &Heading,
) -> Result<SortState> {
    let mut batch = Vec::new();
    let mut used = 0usize;
    let mut runs = Vec::new();
    while let Some(tuple) = step(pager, ctx, input)? {
        check_keys(&tuple, keys)?;
        let bytes = encode_tuple(&tuple)?;
        let need = bytes.len();
        if !batch.is_empty()
            && used
                .checked_add(need)
                .is_none_or(|sum| sum > ctx.sort_memory)
        {
            runs.push(spill_run(ctx, &mut batch, keys)?);
            used = 0;
        }
        used = used.saturating_add(need);
        batch.push(Buffered { tuple, bytes });
        // A single tuple larger than the cap is its own run.
        if used > ctx.sort_memory {
            runs.push(spill_run(ctx, &mut batch, keys)?);
            used = 0;
        }
    }
    if runs.is_empty() {
        let mut rows: Vec<Tuple> = batch.into_iter().map(|item| item.tuple).collect();
        rows.sort_by(|left, right| sort_ord(left, right, keys));
        return Ok(SortState::Memory { rows, pos: 0 });
    }
    if !batch.is_empty() {
        runs.push(spill_run(ctx, &mut batch, keys)?);
    }
    let columns = heading_layouts(pager, heading)?;
    let mut heap = BinaryHeap::new();
    for (index, run) in runs.iter_mut().enumerate() {
        if let Some(tuple) = read_run(&mut run.file, &columns)? {
            heap.push(HeapItem::new(tuple, keys, index));
        }
    }
    Ok(SortState::Merge(Box::new(Merge {
        columns,
        runs,
        heap,
    })))
}

fn spill_run(ctx: &mut Ctx, batch: &mut Vec<Buffered>, keys: &[u16]) -> Result<Run> {
    batch.sort_by(|left, right| sort_ord(&left.tuple, &right.tuple, keys));
    let path = vfs::sort_run_path(&ctx.db_path);
    let mut file = vfs::create_exclusive(&path)?;
    ctx.runs.push(path);
    for item in batch.iter() {
        let len = u32::try_from(item.bytes.len()).map_err(|_| internal("run"))?;
        file.write_all(&len.to_le_bytes())?;
        file.write_all(&item.bytes)?;
    }
    batch.clear();
    file.seek(SeekFrom::Start(0))?;
    Ok(Run { file })
}

fn merge_next(merge: &mut Merge, keys: &[u16]) -> Result<Option<Tuple>> {
    let Some(item) = merge.heap.pop() else {
        return Ok(None);
    };
    if let Some(tuple) = read_run(&mut merge.runs[item.run].file, &merge.columns)? {
        merge.heap.push(HeapItem::new(tuple, keys, item.run));
    }
    Ok(Some(item.tuple))
}

fn read_run(file: &mut File, columns: &[Layout]) -> Result<Option<Tuple>> {
    let mut len_buf = [0u8; 4];
    if !fill(file, &mut len_buf)? {
        return Ok(None);
    }
    let len = usize::try_from(u32::from_le_bytes(len_buf)).map_err(|_| internal("run"))?;
    if len > MAX_TUPLE_BYTES {
        return Err(Error::new(
            ErrorKind::Io {
                kind: std::io::ErrorKind::InvalidData,
            },
            "sort run tuple is too large",
        ));
    }
    let mut body = vec![0u8; len];
    if !fill(file, &mut body)? {
        return Err(Error::new(
            ErrorKind::Io {
                kind: std::io::ErrorKind::UnexpectedEof,
            },
            "sort run ended inside a tuple",
        ));
    }
    decode_tuple(&body, columns).map(Some)
}

/// `false` is a clean end of file. A short read after some bytes is an I/O error.
fn fill(file: &mut File, buf: &mut [u8]) -> Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => {
                return Err(Error::new(
                    ErrorKind::Io {
                        kind: std::io::ErrorKind::UnexpectedEof,
                    },
                    "sort run ended inside a tuple",
                ));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(true)
}

fn heading_layouts<S: Storage>(pager: &mut Pager<S>, heading: &Heading) -> Result<Vec<Layout>> {
    let mut columns = Vec::with_capacity(heading.len());
    for attr in heading.attrs() {
        columns.push(layout_of(pager, &spell_type(&attr.ty))?);
    }
    Ok(columns)
}

fn check_keys(tuple: &Tuple, keys: &[u16]) -> Result<()> {
    if keys
        .iter()
        .any(|ordinal| usize::from(*ordinal) >= tuple.len())
    {
        Err(internal("ordinal"))
    } else {
        Ok(())
    }
}

fn sort_ord(left: &Tuple, right: &Tuple, keys: &[u16]) -> Ordering {
    for &ordinal in keys {
        let order = left.values()[usize::from(ordinal)].cmp(&right.values()[usize::from(ordinal)]);
        if order != Ordering::Equal {
            return order;
        }
    }
    left.cmp(right)
}

impl HeapItem {
    fn new(tuple: Tuple, keys: &[u16], run: usize) -> Self {
        Self {
            tuple,
            keys: keys.to_vec(),
            run,
        }
    }
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for HeapItem {}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        sort_ord(&other.tuple, &self.tuple, &self.keys).then_with(|| other.run.cmp(&self.run))
    }
}

impl PartialEq for TopItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for TopItem {}

impl PartialOrd for TopItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopItem {
    fn cmp(&self, other: &Self) -> Ordering {
        sort_ord(&self.tuple, &other.tuple, &self.by)
    }
}

fn top_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    spec: &TopSpec,
    state: &mut TopState,
) -> Result<Option<Tuple>> {
    if matches!(state, TopState::Pending) {
        let from = top_limit(ctx, &spec.from)?;
        let to = top_limit(ctx, &spec.to)?;
        if from > to {
            return Err(Error::type_error("TOP bounds must satisfy 0 <= n <= m"));
        }
        if to == 0 {
            *state = TopState::Done;
        } else if spec.ordered {
            *state = TopState::Stream { pos: 0, from, to };
        } else {
            let rows = assemble_top(pager, ctx, input, spec, from, to)?;
            *state = TopState::Rows { rows, pos: 0 };
        }
    }
    match state {
        TopState::Pending => Err(internal("top")),
        TopState::Done => Ok(None),
        TopState::Stream { pos, from, to } => loop {
            if *pos >= *to {
                return Ok(None);
            }
            let Some(tuple) = step(pager, ctx, input)? else {
                return Ok(None);
            };
            *pos = pos.checked_add(1).ok_or_else(|| internal("top"))?;
            if *pos <= *from {
                continue;
            }
            return with_position(tuple, *pos, spec.ord).map(Some);
        },
        TopState::Rows { rows, pos } => {
            if *pos >= rows.len() {
                return Ok(None);
            }
            let tuple = rows[*pos].clone();
            *pos += 1;
            Ok(Some(tuple))
        }
    }
}

fn assemble_top<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    spec: &TopSpec,
    from: u64,
    to: u64,
) -> Result<Vec<Tuple>> {
    if to == 0 {
        return Ok(Vec::new());
    }
    let limit = usize::try_from(to).unwrap_or(usize::MAX);
    let mut heap = BinaryHeap::<TopItem>::new();
    let mut used = 0usize;
    while let Some(tuple) = step(pager, ctx, input)? {
        check_keys(&tuple, &spec.by)?;
        if heap.len() == limit {
            let keep = heap
                .peek()
                .is_some_and(|worst| sort_ord(&tuple, &worst.tuple, &spec.by) == Ordering::Less);
            if !keep {
                continue;
            }
            let popped = heap.pop().ok_or_else(|| internal("top"))?;
            used = used.saturating_sub(popped.bytes);
        }
        let bytes = encode_tuple(&tuple)?.len();
        let Some(next) = used.checked_add(bytes) else {
            return Err(sort_exhausted());
        };
        if next > ctx.sort_memory {
            return Err(sort_exhausted());
        }
        used = next;
        heap.push(TopItem {
            tuple,
            by: spec.by.clone(),
            bytes,
        });
    }
    let mut kept: Vec<TopItem> = heap.into_vec();
    kept.sort_by(|left, right| sort_ord(&left.tuple, &right.tuple, &spec.by));
    let start = usize::try_from(from).unwrap_or(usize::MAX);
    if start >= kept.len() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (offset, item) in kept.into_iter().skip(start).enumerate() {
        let position = from
            .checked_add(u64::try_from(offset).map_err(|_| internal("top"))?)
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| internal("top"))?;
        out.push(with_position(item.tuple, position, spec.ord)?);
    }
    Ok(out)
}

fn with_position(tuple: Tuple, position: u64, ord: Option<u16>) -> Result<Tuple> {
    if ord.is_none() {
        return Ok(tuple);
    }
    let position = i64::try_from(position).map_err(|_| internal("top"))?;
    let mut values = tuple.values().to_vec();
    values.push(Value::Int(position));
    Ok(Tuple::new(values))
}

fn top_limit(ctx: &mut Ctx, expr: &BoundScalar) -> Result<u64> {
    match eval_scalar(&mut ctx.types, &ctx.params, expr)? {
        Value::Int(value) if value >= 0 => u64::try_from(value).map_err(|_| internal("top")),
        Value::Int(_) => Err(Error::type_error("TOP bounds must satisfy 0 <= n <= m")),
        _ => Err(Error::type_error("TOP bound must be an integer")),
    }
}

fn sort_exhausted() -> Error {
    Error::new(
        ErrorKind::Limits(LimitKind::Memory),
        "sort memory is exhausted",
    )
}

fn scan_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    spec: &ScanSpec,
    cursor: &mut ScanCursor,
) -> Result<Option<Tuple>> {
    if matches!(cursor, ScanCursor::Pending) {
        let remaining = match &spec.stop {
            Some(bound) => Some(top_limit(ctx, bound)?),
            None => None,
        };
        if remaining == Some(0) {
            *cursor = ScanCursor::Done;
            return Ok(None);
        }
        let start = encode_bounds(ctx, &spec.start)?;
        let end = encode_bounds(ctx, &spec.end)?;
        let rel = stored(ctx, spec.rel)?;
        let index = index_of(&rel, spec.index)?;
        let range = btree::open_range(
            pager,
            index.root,
            start.as_deref(),
            spec.start_inclusive,
            end.as_deref(),
            spec.end_inclusive,
        )?;
        *cursor = ScanCursor::Open(OpenScan {
            range,
            clustered: index.clustered,
            root: rel.root,
            columns: rel.columns,
            left: remaining,
        });
    }
    let ScanCursor::Open(open) = cursor else {
        return Ok(None);
    };
    if open.left == Some(0) {
        return Ok(None);
    }
    let Some((_key, payload)) = open.range.next(pager)? else {
        return Ok(None);
    };
    let tuple = if open.clustered {
        decode_stored_tuple(pager, &payload, &open.columns)?
    } else {
        let Some(body) = btree::get(pager, open.root, &payload)? else {
            return Err(corrupt("index entry has no clustered tuple"));
        };
        decode_stored_tuple(pager, &body, &open.columns)?
    };
    if let Some(left) = open.left.as_mut() {
        *left -= 1;
    }
    charge(ctx)?;
    Ok(Some(tuple))
}

fn lookup_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    rel: RelId,
    index: u32,
    key: &[BoundScalar],
    state: &mut Once,
) -> Result<Option<Tuple>> {
    if matches!(state, Once::Pending) {
        *state = Once::Ready(load_lookup(pager, ctx, rel, index, key)?);
    }
    let Once::Ready(found) = state else {
        return Ok(None);
    };
    let Some(tuple) = found.clone() else {
        *state = Once::Done;
        return Ok(None);
    };
    charge(ctx)?;
    *state = Once::Done;
    Ok(Some(tuple))
}

fn load_lookup<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    rel_id: RelId,
    index_id: u32,
    key: &[BoundScalar],
) -> Result<Option<Tuple>> {
    let mut values = Vec::with_capacity(key.len());
    for scalar in key {
        values.push(eval_scalar(&mut ctx.types, &ctx.params, scalar)?);
    }
    let encoded = encode_tuple_key(&values)?;
    let rel = stored(ctx, rel_id)?;
    let index = index_of(&rel, index_id)?;
    let Some(payload) = btree::get(pager, index.root, &encoded)? else {
        return Ok(None);
    };
    Ok(Some(tuple_from(&rel, index.clustered, pager, &payload)?))
}

pub(super) fn tuple_from<S: Storage>(
    rel: &ExecRel,
    clustered: bool,
    pager: &mut Pager<S>,
    payload: &[u8],
) -> Result<Tuple> {
    if clustered {
        return decode_stored_tuple(pager, payload, &rel.columns);
    }
    let Some(body) = btree::get(pager, rel.root, payload)? else {
        return Err(corrupt("index entry has no clustered tuple"));
    };
    decode_stored_tuple(pager, &body, &rel.columns)
}

fn encode_bounds(ctx: &mut Ctx, scalars: &[BoundScalar]) -> Result<Option<Vec<u8>>> {
    if scalars.is_empty() {
        return Ok(None);
    }
    let mut values = Vec::with_capacity(scalars.len());
    for scalar in scalars {
        values.push(eval_scalar(&mut ctx.types, &ctx.params, scalar)?);
    }
    Ok(Some(encode_tuple_key(&values)?))
}

fn project(tuple: &Tuple, keep: &[u16]) -> Result<Tuple> {
    let mut values = Vec::with_capacity(keep.len());
    for ordinal in keep {
        let Some(value) = tuple.values().get(usize::from(*ordinal)) else {
            return Err(internal("ordinal"));
        };
        values.push(value.clone());
    }
    Ok(Tuple::new(values))
}

pub(super) fn stored(ctx: &Ctx, id: RelId) -> Result<ExecRel> {
    ctx.rels
        .get(&id)
        .cloned()
        .ok_or_else(|| internal("relation"))
}

fn index_of(rel: &ExecRel, id: u32) -> Result<ExecIndex> {
    rel.indexes
        .iter()
        .find(|index| index.id == id)
        .cloned()
        .ok_or_else(|| internal("index"))
}

fn poll(ctx: &Ctx) -> Result<()> {
    if ctx.cancel.load(AtomicOrdering::Relaxed) {
        Err(Error::new(ErrorKind::Aborted, "query was cancelled"))
    } else {
        Ok(())
    }
}

pub(super) fn charge(ctx: &mut Ctx) -> Result<()> {
    poll(ctx)?;
    if ctx.fuel == 0 {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::Fuel),
            "fuel is exhausted",
        ));
    }
    ctx.fuel -= 1;
    Ok(())
}

fn text_at(tuple: &Tuple, index: usize) -> Result<String> {
    match tuple.values().get(index) {
        Some(Value::Text(value)) => Ok(value.clone()),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn int_at(tuple: &Tuple, index: usize) -> Result<i64> {
    match tuple.values().get(index) {
        Some(Value::Int(value)) => Ok(*value),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn bool_at(tuple: &Tuple, index: usize) -> Result<bool> {
    match tuple.values().get(index) {
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn u32_at(tuple: &Tuple, index: usize) -> Result<u32> {
    u32::try_from(int_at(tuple, index)?).map_err(|_| corrupt("catalog id"))
}

struct Staged {
    name: String,
    op: StagedOp,
}

enum StagedOp {
    Insert {
        rows: Vec<Tuple>,
    },
    Union {
        key: Vec<u16>,
        rows: Vec<Tuple>,
    },
    Minus {
        key: Vec<u16>,
        rows: Vec<Tuple>,
    },
    Delete {
        key: Vec<u16>,
        rows: Vec<Tuple>,
    },
    Update {
        key: Vec<u16>,
        pairs: Vec<(Tuple, Tuple)>,
    },
    Replace {
        rows: Vec<Tuple>,
    },
}

fn run_write<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    snap: &CatalogSnapshot,
    planned: &crate::physical::PhysOp,
) -> Result<u64> {
    let staged = stage_writes(pager, ctx, snap, planned)?;
    let written = install_writes(pager, &staged)?;
    enforce_constraints(pager, snap)?;
    Ok(written)
}

fn stage_writes<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    snap: &CatalogSnapshot,
    planned: &crate::physical::PhysOp,
) -> Result<Vec<Staged>> {
    match &planned.kind {
        PhysKind::MultiWrite { arms } => {
            let mut staged = Vec::with_capacity(arms.len());
            for arm in arms {
                staged.push(stage_one(pager, ctx, snap, arm)?);
            }
            Ok(staged)
        }
        _ => Ok(vec![stage_one(pager, ctx, snap, planned)?]),
    }
}

fn stage_one<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    snap: &CatalogSnapshot,
    planned: &crate::physical::PhysOp,
) -> Result<Staged> {
    match &planned.kind {
        PhysKind::DeltaInsert { rel, input } => {
            let (name, _) = base_target(snap, *rel)?;
            Ok(Staged {
                name: name.to_owned(),
                op: StagedOp::Insert {
                    rows: aligned(ctx, pager, input, &planned.heading)?,
                },
            })
        }
        PhysKind::DeltaUnion { rel, input } => {
            let (name, key) = base_target(snap, *rel)?;
            Ok(Staged {
                name: name.to_owned(),
                op: StagedOp::Union {
                    key: key.to_vec(),
                    rows: aligned(ctx, pager, input, &planned.heading)?,
                },
            })
        }
        PhysKind::DeltaMinus { rel, input } => {
            let (name, key) = base_target(snap, *rel)?;
            Ok(Staged {
                name: name.to_owned(),
                op: StagedOp::Minus {
                    key: key.to_vec(),
                    rows: aligned(ctx, pager, input, &planned.heading)?,
                },
            })
        }
        PhysKind::DeltaDelete { rel, input } => {
            let (name, key) = base_target(snap, *rel)?;
            Ok(Staged {
                name: name.to_owned(),
                op: StagedOp::Delete {
                    key: key.to_vec(),
                    rows: drain(pager, ctx, input)?,
                },
            })
        }
        PhysKind::DeltaUpdate { rel, sets, input } => {
            let (name, key) = base_target(snap, *rel)?;
            let rows = drain(pager, ctx, input)?;
            let mut pairs = Vec::with_capacity(rows.len());
            for tuple in &rows {
                pairs.push((
                    tuple.clone(),
                    apply_sets(pager, ctx, &input.heading, tuple, sets)?,
                ));
            }
            Ok(Staged {
                name: name.to_owned(),
                op: StagedOp::Update {
                    key: key.to_vec(),
                    pairs,
                },
            })
        }
        PhysKind::Replace { rel, input } => {
            let (name, _) = base_target(snap, *rel)?;
            let rows = aligned(ctx, pager, input, &planned.heading)?;
            let unique = RelationValue::try_new(planned.heading.clone(), rows)?;
            Ok(Staged {
                name: name.to_owned(),
                op: StagedOp::Replace {
                    rows: unique.iter().cloned().collect(),
                },
            })
        }
        _ => Err(internal("write")),
    }
}

fn install_writes<S: Storage>(pager: &mut Pager<S>, staged: &[Staged]) -> Result<u64> {
    let mut written = 0u64;
    for step in staged {
        written = add_rows(written, install_one(pager, step)?)?;
    }
    Ok(written)
}

fn install_one<S: Storage>(pager: &mut Pager<S>, staged: &Staged) -> Result<u64> {
    match &staged.op {
        StagedOp::Insert { rows } => {
            let mut written = 0u64;
            for tuple in rows {
                insert_tuple(pager, &staged.name, tuple)?;
                written = add_rows(written, 1)?;
            }
            Ok(written)
        }
        StagedOp::Union { key, rows } => {
            let mut written = 0u64;
            for tuple in rows {
                let values = key_values(tuple, key)?;
                match get_key(pager, &staged.name, &values)? {
                    Some(stored) if &stored == tuple => {}
                    Some(_) => return Err(key_conflict()),
                    None => {
                        insert_tuple(pager, &staged.name, tuple)?;
                        written = add_rows(written, 1)?;
                    }
                }
            }
            Ok(written)
        }
        StagedOp::Minus { key, rows } => {
            let mut written = 0u64;
            for tuple in rows {
                let values = key_values(tuple, key)?;
                if get_key(pager, &staged.name, &values)?.as_ref() == Some(tuple) {
                    delete_key(pager, &staged.name, &values)?;
                    written = add_rows(written, 1)?;
                }
            }
            Ok(written)
        }
        StagedOp::Delete { key, rows } => {
            let mut written = 0u64;
            for tuple in rows {
                delete_key(pager, &staged.name, &key_values(tuple, key)?)?;
                written = add_rows(written, 1)?;
            }
            Ok(written)
        }
        StagedOp::Update { key, pairs } => {
            for (old, _) in pairs {
                delete_key(pager, &staged.name, &key_values(old, key)?)?;
            }
            let mut written = 0u64;
            for (old, new_tuple) in pairs {
                let changed = key_values(old, key)? != key_values(new_tuple, key)?;
                insert_tuple(pager, &staged.name, new_tuple)?;
                written = add_rows(written, if changed { 2 } else { 1 })?;
            }
            Ok(written)
        }
        StagedOp::Replace { rows } => replace_relation(pager, &staged.name, rows),
    }
}

fn aligned<S: Storage>(
    ctx: &mut Ctx,
    pager: &mut Pager<S>,
    input: &crate::physical::PhysOp,
    target: &Heading,
) -> Result<Vec<Tuple>> {
    let rows = drain(pager, ctx, input)?;
    let mut out = Vec::with_capacity(rows.len());
    for tuple in rows {
        out.push(align(&input.heading, &tuple, target)?);
    }
    Ok(out)
}

fn drain<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &crate::physical::PhysOp,
) -> Result<Vec<Tuple>> {
    let mut node = build(input)?;
    let mut rows = Vec::new();
    while let Some(tuple) = step(pager, ctx, &mut node)? {
        rows.push(tuple);
    }
    Ok(rows)
}

fn apply_sets<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    heading: &Heading,
    tuple: &Tuple,
    sets: &[(u16, BoundScalar)],
) -> Result<Tuple> {
    let mut pending = Vec::with_capacity(sets.len());
    for (ordinal, scalar) in sets {
        let value = if reads_stored_scalar(scalar) {
            with_store(pager, ctx, |types, params, host| {
                eval_scalar_hosted(types, params, heading, tuple, scalar, host)
            })?
        } else {
            eval_extend_item(&mut ctx.types, &ctx.params, heading, tuple, scalar)?
        };
        pending.push((*ordinal, value));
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

fn base_target(snap: &CatalogSnapshot, id: RelId) -> Result<(&str, &[u16])> {
    let (name, stored) = snap
        .rels
        .iter()
        .find(|(_, rel)| rel.id == id)
        .ok_or_else(|| internal("relation"))?;
    if stored.kind != RelKind::Base {
        return Err(Error::type_error(format!("cannot assign to `{name}`")));
    }
    let key = stored.keys.first().ok_or_else(|| internal("key"))?;
    Ok((name.as_str(), key.as_slice()))
}

fn add_rows(written: u64, extra: u64) -> Result<u64> {
    written
        .checked_add(extra)
        .ok_or_else(|| internal("tuple count"))
}

/// `CHECK DATABASE`. Structural faults, sequential inclusion, a false predicate, and low fanout.
///
/// An underfull non-root page is a row, not [`ErrorKind::Corruption`], except the
/// single-cell waiver. A page that cannot be read is still an error. A general
/// boolean constraint that is false is a `constraint` row. An inclusion keeps
/// its sequential-scan row and is not re-proved here.
pub(crate) fn check_database<S: Storage>(pager: &mut Pager<S>) -> Result<RelationValue> {
    let heading = Heading::try_new(vec![
        (
            Ident::builtin("kind"),
            TypeRef::named(Ident::builtin("Text")),
        ),
        (
            Ident::builtin("detail"),
            TypeRef::named(Ident::builtin("Text")),
        ),
    ])?;
    let mut rows = Vec::new();
    for (name, root) in stored_roots(pager)? {
        match btree::audit(pager, root) {
            Ok(low) => {
                for fault in low {
                    rows.push(check_row(
                        "low fanout",
                        &format!("{name} page {}: {}", fault.page_id, fault.detail),
                    ));
                }
                if let Some(detail) = distinct_mismatch(pager, &name)? {
                    rows.push(check_row("structural", &detail));
                }
            }
            Err(err) if matches!(err.kind, ErrorKind::Corruption { .. }) => {
                rows.push(check_row("structural", &format!("{name}: {}", err.message)));
            }
            Err(err) => return Err(err),
        }
    }
    let snap = load_snapshot(pager)?;
    for row in catalog_rows(pager, "sys.Constraints")? {
        let name = text_at(&row, 0)?;
        let Some(Value::Bytes(bytes)) = row.values().get(2) else {
            rows.push(check_row("structural", "catalog constraint"));
            continue;
        };
        let pred = match decode_pred(bytes) {
            Ok(pred) => pred,
            Err(err) if matches!(err.kind, ErrorKind::Corruption { .. }) => {
                rows.push(check_row("structural", &format!("{name}: {}", err.message)));
                continue;
            }
            Err(err) => return Err(err),
        };
        let pair = match inclusion_pair(&snap, &pred) {
            Ok(pair) => pair,
            Err(err) if matches!(err.kind, ErrorKind::Corruption { .. }) => {
                rows.push(check_row("structural", &format!("{name}: {}", err.message)));
                continue;
            }
            Err(err) => return Err(err),
        };
        let Some((_, superset)) = pair else {
            match eval_general(pager, &snap, &pred) {
                Ok(true) => {}
                Ok(false) => rows.push(check_row("constraint", &name)),
                Err(err) if matches!(err.kind, ErrorKind::Corruption { .. }) => {
                    rows.push(check_row("structural", &format!("{name}: {}", err.message)));
                }
                Err(err) => return Err(err),
            }
            continue;
        };
        match leading_index(pager, &superset.name, &superset.attr_names) {
            Ok(Some(_)) => {}
            Ok(None) => rows.push(check_row("sequential inclusion", &name)),
            Err(err) if matches!(err.kind, ErrorKind::Corruption { .. }) => {
                rows.push(check_row("structural", &format!("{name}: {}", err.message)));
            }
            Err(err) => return Err(err),
        }
    }
    RelationValue::try_new(heading, rows)
}

fn check_row(kind: &str, detail: &str) -> Tuple {
    Tuple::new(vec![
        Value::Text(kind.to_owned()),
        Value::Text(detail.to_owned()),
    ])
}

fn stored_roots<S: Storage>(pager: &mut Pager<S>) -> Result<Vec<(String, u32)>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in catalog_rows(pager, "sys.Relations")? {
        if text_at(&row, 2)? == "view" {
            continue;
        }
        let name = text_at(&row, 0)?;
        let root = u32_at(&row, 3)?;
        if root == 0 || !seen.insert(root) {
            continue;
        }
        out.push((name, root));
    }
    for row in catalog_rows(pager, "sys.Indexes")? {
        if bool_at(&row, 5)? {
            continue;
        }
        let name = text_at(&row, 0)?;
        let root = u32_at(&row, 3)?;
        if root == 0 || !seen.insert(root) {
            continue;
        }
        out.push((name, root));
    }
    Ok(out)
}

const MAX_OFFENDERS: usize = 16;

struct IncSide {
    name: String,
    ordinals: Vec<u16>,
    heading: Heading,
    attr_names: Vec<String>,
}

/// Keys were checked while the write was applied. This runs every stored predicate
/// against the post-statement database. A false result restores nothing by itself.
pub(crate) fn enforce_constraints<S: Storage>(
    pager: &mut Pager<S>,
    snap: &CatalogSnapshot,
) -> Result<()> {
    for row in catalog_rows(pager, "sys.Constraints")? {
        let name = text_at(&row, 0)?;
        let Some(Value::Bytes(bytes)) = row.values().get(2) else {
            return Err(corrupt("catalog constraint"));
        };
        let pred = decode_pred(bytes)?;
        if let Some((subset, superset)) = inclusion_pair(snap, &pred)? {
            enforce_inclusion(pager, &name, &subset, &superset)?;
            continue;
        }
        if !eval_general(pager, snap, &pred)? {
            return Err(Error::new(
                ErrorKind::Constraint {
                    name: name.clone(),
                    kind: ConstraintKind::Database,
                },
                format!("constraint `{name}` is false"),
            ));
        }
    }
    Ok(())
}

fn eval_general<S: Storage>(
    pager: &mut Pager<S>,
    snap: &CatalogSnapshot,
    pred: &BoundBool,
) -> Result<bool> {
    let mut ids = HashSet::new();
    collect_rels(pred, &mut ids);
    let mut rels = HashMap::new();
    for id in ids {
        let (name, stored) = snap
            .rels
            .iter()
            .find(|(_, rel)| rel.id == id)
            .ok_or_else(|| internal("relation"))?;
        let rows = scan_rel(pager, name.as_str())?;
        // The stored predicate names attributes `v0`, `v1`, … by ordinal.
        let heading = ordinal_heading(&stored.heading)?;
        rels.insert(id, RelationValue::try_new(heading, rows)?);
    }
    crate::exec::interpret::eval_closed_bool(&snap.types, &rels, pred)
}

fn ordinal_heading(heading: &Heading) -> Result<Heading> {
    let mut attrs = Vec::with_capacity(heading.len());
    for (index, attr) in heading.attrs().iter().enumerate() {
        attrs.push((Ident::new(&format!("v{index}"))?, attr.ty.clone()));
    }
    Heading::try_new(attrs)
}

fn collect_rels(pred: &BoundBool, out: &mut HashSet<RelId>) {
    match pred {
        BoundBool::Lit(_) => {}
        BoundBool::Not(inner) => collect_rels(inner, out),
        BoundBool::And(left, right) | BoundBool::Or(left, right) => {
            collect_rels(left, out);
            collect_rels(right, out);
        }
        BoundBool::Cmp(left, _, right) | BoundBool::StartsWith(left, right) => {
            collect_scalar(left, out);
            collect_scalar(right, out);
        }
        BoundBool::RelCmp(left, _, right) => {
            collect_bound(left, out);
            collect_bound(right, out);
        }
        BoundBool::Exists(inner) => collect_bound(inner, out),
        BoundBool::Is { scrutinee, .. } => collect_scalar(scrutinee, out),
        BoundBool::Case { scrutinee, arms } => {
            collect_scalar(scrutinee, out);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    collect_rels(guard, out);
                }
                match &arm.body {
                    BoundCaseBody::Bool(inner) => collect_rels(inner, out),
                    BoundCaseBody::Scalar(inner) => collect_scalar(inner, out),
                }
            }
        }
    }
}

fn collect_scalar(expr: &BoundScalar, out: &mut HashSet<RelId>) {
    match expr {
        BoundScalar::Attr(_) | BoundScalar::Lit(_) | BoundScalar::Param(_) => {}
        BoundScalar::Selector { arg, .. }
        | BoundScalar::The(arg)
        | BoundScalar::Cast { arg, .. }
        | BoundScalar::Unary(_, arg) => collect_scalar(arg, out),
        BoundScalar::Binary(_, left, right) => {
            collect_scalar(left, out);
            collect_scalar(right, out);
        }
        BoundScalar::If(pred, left, right) => {
            collect_rels(pred, out);
            collect_scalar(left, out);
            collect_scalar(right, out);
        }
        BoundScalar::Construct { fields, .. } => {
            for field in fields {
                collect_scalar(field, out);
            }
        }
        BoundScalar::Case { scrutinee, arms } => {
            collect_scalar(scrutinee, out);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    collect_rels(guard, out);
                }
                match &arm.body {
                    BoundCaseBody::Bool(inner) => collect_rels(inner, out),
                    BoundCaseBody::Scalar(inner) => collect_scalar(inner, out),
                }
            }
        }
        BoundScalar::Tuple { fields, .. } => {
            for field in fields {
                collect_scalar(field, out);
            }
        }
        BoundScalar::Rel(inner) => collect_bound(inner, out),
    }
}

fn collect_bound(bound: &Bound, out: &mut HashSet<RelId>) {
    match &bound.kind {
        BoundKind::Get { rel } => {
            out.insert(*rel);
        }
        BoundKind::Literal { rows } => {
            for row in rows {
                for scalar in row {
                    collect_scalar(scalar, out);
                }
            }
        }
        BoundKind::Dee | BoundKind::Dum | BoundKind::Image | BoundKind::WithRef { .. } => {}
        BoundKind::Let { value, body }
        | BoundKind::Join {
            left: value,
            right: body,
            ..
        }
        | BoundKind::Times {
            left: value,
            right: body,
        }
        | BoundKind::Union(value, body)
        | BoundKind::Minus(value, body)
        | BoundKind::Intersect(value, body)
        | BoundKind::Matching {
            left: value,
            right: body,
            ..
        }
        | BoundKind::NotMatching {
            left: value,
            right: body,
            ..
        } => {
            collect_bound(value, out);
            collect_bound(body, out);
        }
        BoundKind::Project { input, .. }
        | BoundKind::Rename { input }
        | BoundKind::Group { input, .. }
        | BoundKind::TClose { input, .. }
        | BoundKind::Ungroup { input, .. }
        | BoundKind::Wrap { input, .. }
        | BoundKind::Unwrap { input, .. }
        | BoundKind::Insert { input, .. }
        | BoundKind::Assign { input, .. } => collect_bound(input, out),
        BoundKind::Restrict { input, pred } => {
            collect_bound(input, out);
            collect_rels(pred, out);
        }
        BoundKind::Extend { input, items } => {
            collect_bound(input, out);
            for item in items {
                collect_scalar(item, out);
            }
        }
        BoundKind::Summarize { input, aggs, .. } => {
            collect_bound(input, out);
            for agg in aggs {
                if let Some(arg) = &agg.arg {
                    collect_scalar(arg, out);
                }
            }
        }
        BoundKind::Top {
            input, from, to, ..
        } => {
            collect_bound(input, out);
            collect_scalar(from, out);
            collect_scalar(to, out);
        }
        BoundKind::Delete { rel, pred } => {
            out.insert(*rel);
            collect_rels(pred, out);
        }
        BoundKind::Update { rel, pred, sets } => {
            out.insert(*rel);
            collect_rels(pred, out);
            for (_, scalar) in sets {
                collect_scalar(scalar, out);
            }
        }
        BoundKind::Writes { arms } => {
            for arm in arms {
                collect_bound(arm, out);
            }
        }
    }
}

fn inclusion_pair(snap: &CatalogSnapshot, pred: &BoundBool) -> Result<Option<(IncSide, IncSide)>> {
    let (left, right) = match pred {
        BoundBool::RelCmp(left, RelCmpOp::SubsetEq, right) => (left.as_ref(), right.as_ref()),
        BoundBool::RelCmp(left, RelCmpOp::SupersetEq, right) => (right.as_ref(), left.as_ref()),
        _ => return Ok(None),
    };
    let Some(subset) = inclusion_side(snap, left)? else {
        return Ok(None);
    };
    let Some(superset) = inclusion_side(snap, right)? else {
        return Ok(None);
    };
    Ok(Some((subset, superset)))
}

fn inclusion_side(snap: &CatalogSnapshot, bound: &Bound) -> Result<Option<IncSide>> {
    match &bound.kind {
        BoundKind::Get { rel } => {
            let (name, stored) = stored_by_id(snap, *rel)?;
            if stored.kind == RelKind::View {
                return Ok(None);
            }
            let mut ordinals = Vec::with_capacity(stored.heading.len());
            for ord in 0..stored.heading.len() {
                ordinals.push(u16::try_from(ord).map_err(|_| internal("ordinal"))?);
            }
            let attr_names = stored
                .heading
                .attrs()
                .iter()
                .map(|attr| attr.name.as_str().to_owned())
                .collect();
            Ok(Some(IncSide {
                name: name.to_owned(),
                ordinals,
                heading: bound.heading.clone(),
                attr_names,
            }))
        }
        BoundKind::Rename { input } => {
            let Some(mut side) = inclusion_side(snap, input)? else {
                return Ok(None);
            };
            side.heading = bound.heading.clone();
            Ok(Some(side))
        }
        BoundKind::Project { input, keep } => {
            let Some(side) = inclusion_side(snap, input)? else {
                return Ok(None);
            };
            let mut ordinals = Vec::with_capacity(keep.len());
            let mut attr_names = Vec::with_capacity(keep.len());
            for ord in keep {
                let index = usize::from(*ord);
                let Some(stored) = side.ordinals.get(index) else {
                    return Err(corrupt("catalog constraint"));
                };
                let Some(attr) = side.attr_names.get(index) else {
                    return Err(corrupt("catalog constraint"));
                };
                ordinals.push(*stored);
                attr_names.push(attr.clone());
            }
            Ok(Some(IncSide {
                name: side.name,
                ordinals,
                heading: bound.heading.clone(),
                attr_names,
            }))
        }
        _ => Ok(None),
    }
}

fn stored_by_id(snap: &CatalogSnapshot, id: RelId) -> Result<(&str, &crate::logical::StoredRel)> {
    snap.rels
        .iter()
        .find(|(_, rel)| rel.id == id)
        .map(|(name, rel)| (name.as_str(), rel))
        .ok_or_else(|| corrupt("catalog relation"))
}

fn enforce_inclusion<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    subset: &IncSide,
    superset: &IncSide,
) -> Result<()> {
    let rows = scan_rel(pager, &subset.name)?;
    let mut offenders = Vec::new();
    if let Some(index) = leading_index(pager, &superset.name, &superset.attr_names)? {
        for tuple in &rows {
            if offenders.len() == MAX_OFFENDERS {
                break;
            }
            let key = key_values(tuple, &subset.ordinals)?;
            if probe_index(pager, &index, &key)?.is_empty() {
                offenders.push(Tuple::new(key));
            }
        }
    } else {
        let mut present = HashSet::new();
        for tuple in scan_rel(pager, &superset.name)? {
            present.insert(encode_tuple_key(&key_values(&tuple, &superset.ordinals)?)?);
        }
        for tuple in &rows {
            if offenders.len() == MAX_OFFENDERS {
                break;
            }
            let key = key_values(tuple, &subset.ordinals)?;
            if !present.contains(&encode_tuple_key(&key)?) {
                offenders.push(Tuple::new(key));
            }
        }
    }
    if offenders.is_empty() {
        return Ok(());
    }
    let sample = RelationValue::try_new(subset.heading.clone(), offenders)?;
    Err(Error::new(
        ErrorKind::Constraint {
            name: name.to_owned(),
            kind: ConstraintKind::Inclusion,
        },
        format!("inclusion `{name}` is false"),
    )
    .with_offenders(sample))
}

fn leading_index<S: Storage>(
    pager: &mut Pager<S>,
    rel: &str,
    prefix: &[String],
) -> Result<Option<String>> {
    if prefix.is_empty() {
        return Ok(None);
    }
    for row in catalog_rows(pager, "sys.Indexes")? {
        if text_at(&row, 2)? != rel {
            continue;
        }
        let index_name = text_at(&row, 0)?;
        let attrs = index_attr_names(pager, &index_name)?;
        if attrs.len() >= prefix.len() && attrs[..prefix.len()] == prefix[..] {
            return Ok(Some(index_name));
        }
    }
    Ok(None)
}

fn index_attr_names<S: Storage>(pager: &mut Pager<S>, index_name: &str) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    for row in catalog_rows(pager, "sys.IndexAttrs")? {
        if text_at(&row, 0)? != index_name {
            continue;
        }
        parts.push((int_at(&row, 1)?, text_at(&row, 2)?));
    }
    parts.sort_by_key(|(position, _)| *position);
    let mut names = Vec::with_capacity(parts.len());
    for (expected, (position, name)) in parts.into_iter().enumerate() {
        let slot = i64::try_from(expected).map_err(|_| corrupt("catalog index"))?;
        if position != slot {
            return Err(corrupt("catalog index"));
        }
        names.push(name);
    }
    Ok(names)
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

fn corrupt(message: &'static str) -> Error {
    Error::new(ErrorKind::Corruption { page_id: None }, message)
}

pub(super) fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}
