//! Streaming physical operators.
//!
//! `IndexScan`, `IndexLookup`, `Filter`, `Project`, `HashDistinct`, `Sort`,
//! `Literal`, and `Empty` produce tuples. Every other operator returns
//! [`ErrorKind::Unsupported`]. A stored tuple or a literal row spends one unit
//! of fuel. Sort does not spend it again. It keeps encoded tuples up to
//! `sort_memory`, then writes `{db}-tmp-{pid}-{seq}` runs and merges them.
//! Dropping the cursor unlinks those runs. `IS` is evaluated by [`Filter`];
//! it is not an index bound.
//!
//! [`ErrorKind::Unsupported`]: crate::error::ErrorKind::Unsupported
//! [`Filter`]: crate::physical::PhysKind::Filter

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use crate::ast::RelExpr;
use crate::catalog::{catalog_rows, layout_of, load_snapshot, spell_type};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::MAX_TUPLE_BYTES;
use crate::logical::{
    BoundBool, BoundScalar, CatalogSnapshot, RelId, RelKind, TypeEnv, bind_query, lower, rewrite,
};
use crate::physical::{self, IndexStat, Order, PhysCatalog, PhysKind, PhysOp, RelStat};
use crate::storage::btree::{self, tuple_count};
use crate::storage::codec::{Layout, decode_tuple, encode_tuple, encode_tuple_key};
use crate::storage::pager::Pager;
use crate::storage::vfs::{self, Storage};
use crate::value::{Heading, Ident, RelationValue, Tuple, TypeRef, Value};

use super::expr::{eval_bool, eval_scalar};

/// A plan opened on one transaction. `next` borrows the pager for the cursor's life.
pub(crate) struct QueryCursor<'a, S: Storage> {
    pager: &'a mut Pager<S>,
    heading: Heading,
    ctx: Ctx,
    root: Node,
}

struct Ctx {
    fuel: u64,
    cancel: Arc<AtomicBool>,
    params: Vec<Value>,
    types: TypeEnv,
    rels: HashMap<RelId, ExecRel>,
    sort_memory: usize,
    db_path: PathBuf,
    /// Run files this cursor must unlink, including after an error.
    runs: Vec<PathBuf>,
}

#[derive(Clone)]
struct ExecRel {
    root: u32,
    columns: Vec<Layout>,
    indexes: Vec<ExecIndex>,
}

#[derive(Clone)]
struct ExecIndex {
    id: u32,
    root: u32,
    unique: bool,
    clustered: bool,
    attrs: Vec<u16>,
}

#[derive(Clone)]
struct ScanSpec {
    rel: RelId,
    index: u32,
    start: Vec<BoundScalar>,
    start_inclusive: bool,
    end: Vec<BoundScalar>,
    end_inclusive: bool,
}

enum Node {
    Scan {
        spec: ScanSpec,
        rows: Option<Vec<Tuple>>,
        pos: usize,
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
    Empty,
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
}

/// Fuel, cancel, and the sort spill budget for one cursor.
pub(crate) struct QueryLimits {
    pub(crate) fuel: u64,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) sort_memory: usize,
    pub(crate) db_path: PathBuf,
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
            cancel: limits.cancel,
            params: params.to_vec(),
            types: snap.types,
            rels,
            sort_memory: limits.sort_memory,
            db_path: limits.db_path,
            runs: Vec::new(),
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
            indexes.push(IndexStat {
                id: index.id,
                attrs: index.attrs.clone(),
                unique: index.unique,
                clustered: index.clustered,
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
    match &op.kind {
        PhysKind::Filter { input, .. }
        | PhysKind::Project { input, .. }
        | PhysKind::HashDistinct { input }
        | PhysKind::Sort { input, .. } => check_supported(input),
        _ => Ok(()),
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
        | PhysKind::Literal { .. }
        | PhysKind::Empty => return Ok(()),
        PhysKind::Extend { .. } => "extend",
        PhysKind::HashJoin { .. }
        | PhysKind::MergeJoin { .. }
        | PhysKind::IndexNestedLoop { .. }
        | PhysKind::NestedLoop { .. }
        | PhysKind::HashSemi { .. }
        | PhysKind::HashAnti { .. }
        | PhysKind::IndexSemi { .. }
        | PhysKind::IndexAnti { .. } => "join",
        PhysKind::HashUnion { .. }
        | PhysKind::HashMinus { .. }
        | PhysKind::HashIntersect { .. } => "set",
        PhysKind::HashAggregate { .. } | PhysKind::StreamAggregate { .. } => "aggregate",
        PhysKind::Materialize { .. } | PhysKind::WithRead { .. } => "with",
        PhysKind::Group { .. }
        | PhysKind::Ungroup { .. }
        | PhysKind::Wrap { .. }
        | PhysKind::Unwrap { .. } => "group",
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
        } => Node::Scan {
            spec: ScanSpec {
                rel: *rel,
                index: *index,
                start: start.clone(),
                start_inclusive: *start_inclusive,
                end: end.clone(),
                end_inclusive: *end_inclusive,
            },
            rows: None,
            pos: 0,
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
        PhysKind::Empty => Node::Empty,
        _ => return Err(internal("operator")),
    })
}

fn step<S: Storage>(pager: &mut Pager<S>, ctx: &mut Ctx, node: &mut Node) -> Result<Option<Tuple>> {
    poll(ctx)?;
    match node {
        Node::Scan { spec, rows, pos } => scan_next(pager, ctx, spec, rows, pos),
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
        } => loop {
            let Some(tuple) = step(pager, ctx, input)? else {
                return Ok(None);
            };
            if eval_bool(&mut ctx.types, &ctx.params, heading, &tuple, pred)? {
                return Ok(Some(tuple));
            }
        },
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
        Node::Empty => Ok(None),
    }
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

fn scan_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    spec: &ScanSpec,
    rows: &mut Option<Vec<Tuple>>,
    pos: &mut usize,
) -> Result<Option<Tuple>> {
    if rows.is_none() {
        let loaded = load_scan(pager, ctx, spec)?;
        *rows = Some(loaded);
    }
    let table = rows.as_ref().ok_or_else(|| internal("scan"))?;
    if *pos >= table.len() {
        return Ok(None);
    }
    charge(ctx)?;
    let tuple = table[*pos].clone();
    *pos += 1;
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

fn load_scan<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    spec: &ScanSpec,
) -> Result<Vec<Tuple>> {
    let start = encode_bounds(ctx, &spec.start)?;
    let end = encode_bounds(ctx, &spec.end)?;
    let rel = stored(ctx, spec.rel)?;
    let index = index_of(&rel, spec.index)?;
    let records = btree::scan(pager, index.root)?;
    let mut rows = Vec::new();
    for (key, payload) in records {
        if !in_bounds(
            &key,
            start.as_deref(),
            spec.start_inclusive,
            end.as_deref(),
            spec.end_inclusive,
        ) {
            continue;
        }
        rows.push(tuple_from(&rel, index.clustered, pager, &payload)?);
    }
    Ok(rows)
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

fn tuple_from<S: Storage>(
    rel: &ExecRel,
    clustered: bool,
    pager: &mut Pager<S>,
    payload: &[u8],
) -> Result<Tuple> {
    if clustered {
        return decode_tuple(payload, &rel.columns);
    }
    let Some(body) = btree::get(pager, rel.root, payload)? else {
        return Err(corrupt("index entry has no clustered tuple"));
    };
    decode_tuple(&body, &rel.columns)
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

fn in_bounds(
    key: &[u8],
    start: Option<&[u8]>,
    start_inclusive: bool,
    end: Option<&[u8]>,
    end_inclusive: bool,
) -> bool {
    if let Some(start) = start {
        if start_inclusive {
            if key < start {
                return false;
            }
        } else if key.starts_with(start) || key < start {
            return false;
        }
    }
    if let Some(end) = end {
        if end_inclusive {
            if !(key.starts_with(end) || key <= end) {
                return false;
            }
        } else if key >= end {
            return false;
        }
    }
    true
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

fn stored(ctx: &Ctx, id: RelId) -> Result<ExecRel> {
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

fn charge(ctx: &mut Ctx) -> Result<()> {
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

fn corrupt(message: &'static str) -> Error {
    Error::new(ErrorKind::Corruption { page_id: None }, message)
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}
