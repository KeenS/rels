//! Semi-naive transitive closure.
//!
//! New pairs are `(delta.from, base.to)`. Derived edges stay out of the
//! adjacency map, so a pair already in the result is not expanded again.
//! The base and the new pairs are counted against `hash_memory`. When a new
//! pair does not fit, the partial closure is dropped and the same base is
//! closed from radix runs. A spill re-read does not spend fuel.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::physical::PhysOp;
use crate::storage::codec::{Layout, encode_tuple, encode_tuple_key};
use crate::storage::pager::Pager;
use crate::storage::vfs::{self, Storage};
use crate::value::{Heading, Tuple, Value};

use super::hashspill;
use super::{Ctx, Node};

pub(super) enum TCloseState {
    Pending,
    Rows {
        rows: Vec<Tuple>,
        pos: usize,
    },
    Disk {
        path: PathBuf,
        columns: Vec<Layout>,
        reader: Option<hashspill::TupleReader>,
    },
}

pub(super) fn tclose_node(input: &PhysOp, from: u16, to: u16) -> Result<Node> {
    Ok(Node::TClose {
        heading: input.heading.clone(),
        from,
        to,
        input: Box::new(super::build(input)?),
        state: Box::new(TCloseState::Pending),
    })
}

pub(super) fn tclose_next<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    heading: &Heading,
    from: u16,
    to: u16,
    state: &mut TCloseState,
) -> Result<Option<Tuple>> {
    if let TCloseState::Pending = state {
        *state = compute(pager, ctx, input, heading, from, to)?;
    }
    match state {
        TCloseState::Pending => Err(super::internal("tclose")),
        TCloseState::Rows { rows, pos } => {
            if *pos >= rows.len() {
                return Ok(None);
            }
            super::charge(ctx)?;
            let tuple = rows[*pos].clone();
            *pos += 1;
            Ok(Some(tuple))
        }
        TCloseState::Disk {
            path,
            columns,
            reader,
        } => {
            if reader.is_none() {
                *reader = Some(hashspill::TupleReader::open(path, columns)?);
            }
            let reader = reader.as_mut().ok_or_else(|| super::internal("tclose"))?;
            match reader.next()? {
                Some(tuple) => {
                    super::charge(ctx)?;
                    Ok(Some(tuple))
                }
                None => Ok(None),
            }
        }
    }
}

fn compute<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    input: &mut Node,
    heading: &Heading,
    from: u16,
    to: u16,
) -> Result<TCloseState> {
    let collected = super::collect_keyed(pager, ctx, input, 0, |tuple| {
        super::key_bytes(tuple, &[from])
    })?;
    match collected {
        super::Collected::Mem { rows, held } => {
            if rows.is_empty() {
                hashspill::release(ctx, held);
                return Ok(TCloseState::Rows {
                    rows: Vec::new(),
                    pos: 0,
                });
            }
            let base: Vec<Tuple> = rows.iter().map(|row| row.tuple.clone()).collect();
            let mut extra = 0usize;
            let closed = close_mem(ctx, &rows, from, to, &mut extra);
            hashspill::release(ctx, held.saturating_add(extra));
            match closed {
                Ok(out) => Ok(TCloseState::Rows { rows: out, pos: 0 }),
                Err(err) if is_memory(&err) => {
                    close_disk(pager, ctx, heading, from, to, Base::Rows(base))
                }
                Err(err) => Err(err),
            }
        }
        super::Collected::Disk(parts) => {
            close_disk(pager, ctx, heading, from, to, Base::Parts(parts))
        }
    }
}

fn close_mem(
    ctx: &mut Ctx,
    rows: &[super::Held],
    from: u16,
    to: u16,
    extra: &mut usize,
) -> Result<Vec<Tuple>> {
    let mut adj: HashMap<Vec<u8>, Vec<Value>> = HashMap::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut result = Vec::new();
    let mut delta = Vec::new();
    for row in rows {
        let end = super::slot(&row.tuple, to)?.clone();
        adj.entry(row.key.clone()).or_default().push(end);
        let key = encode_tuple(&row.tuple)?;
        if seen.insert(key) {
            delta.push(row.tuple.clone());
            result.push(row.tuple.clone());
        }
    }
    let template = result
        .first()
        .ok_or_else(|| super::internal("tclose"))?
        .values()
        .to_vec();
    while !delta.is_empty() {
        let mut next = Vec::new();
        for tuple in delta {
            let start = super::slot(&tuple, from)?.clone();
            let mid = super::slot(&tuple, to)?.clone();
            let mid_key = encode_tuple_key(&[mid])?;
            let Some(ends) = adj.get(&mid_key).cloned() else {
                continue;
            };
            for end in ends {
                let new_tuple = make_pair(&template, from, to, &start, &end)?;
                let new_key = encode_tuple(&new_tuple)?;
                if !seen.insert(new_key) {
                    continue;
                }
                let bytes = encode_tuple(&new_tuple)?.len();
                super::remember(ctx, bytes)?;
                *extra = extra.saturating_add(bytes);
                result.push(new_tuple.clone());
                next.push(new_tuple);
            }
        }
        delta = next;
    }
    Ok(result)
}

enum Base {
    Rows(Vec<Tuple>),
    Parts(BTreeMap<u8, PathBuf>),
}

fn close_disk<S: Storage>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    heading: &Heading,
    from: u16,
    to: u16,
    base: Base,
) -> Result<TCloseState> {
    let columns = super::heading_layouts(pager, heading)?;
    let mut adj = Radix::new();
    let mut seen = Radix::new();
    let mut output = hashspill::create_run(ctx)?;
    let mut delta = hashspill::create_run(ctx)?;
    let mut template = None;
    match base {
        Base::Rows(rows) => {
            if rows.is_empty() {
                return Ok(TCloseState::Rows {
                    rows: Vec::new(),
                    pos: 0,
                });
            }
            for tuple in &rows {
                let key = super::key_bytes(tuple, &[from])?;
                adj.insert(ctx, &key, tuple)?;
                seed(
                    ctx,
                    &columns,
                    &mut seen,
                    &mut output,
                    &mut delta,
                    &mut template,
                    tuple,
                )?;
            }
        }
        Base::Parts(parts) => {
            let paths: Vec<PathBuf> = parts.values().cloned().collect();
            adj = Radix::from_parts(parts);
            for path in paths {
                let mut reader = hashspill::TupleReader::open(&path, &columns)?;
                while let Some(tuple) = reader.next()? {
                    seed(
                        ctx,
                        &columns,
                        &mut seen,
                        &mut output,
                        &mut delta,
                        &mut template,
                        &tuple,
                    )?;
                }
            }
        }
    }
    let template = template.ok_or_else(|| super::internal("tclose"))?;
    let mut delta_path = hashspill::finish(delta);
    loop {
        let mut next: Option<hashspill::RunFile> = None;
        let mut produced = 0usize;
        let mut reader = hashspill::TupleReader::open(&delta_path, &columns)?;
        while let Some(tuple) = reader.next()? {
            let start = super::slot(&tuple, from)?.clone();
            let mid = super::slot(&tuple, to)?.clone();
            let mid_key = encode_tuple_key(&[mid])?;
            let edges = adj.lookup(ctx, &columns, &mid_key, |edge| {
                super::key_bytes(edge, &[from])
            })?;
            for edge in edges {
                let end = super::slot(&edge, to)?.clone();
                let new_tuple = make_pair(&template, from, to, &start, &end)?;
                let new_key = encode_tuple(&new_tuple)?;
                if seen.contains(ctx, &columns, &new_key, |stored| encode_tuple(stored))? {
                    continue;
                }
                seen.insert(ctx, &new_key, &new_tuple)?;
                output.write_tuple(&new_tuple)?;
                if next.is_none() {
                    next = Some(hashspill::create_run(ctx)?);
                }
                next.as_mut()
                    .ok_or_else(|| super::internal("tclose"))?
                    .write_tuple(&new_tuple)?;
                produced += 1;
            }
        }
        if produced == 0 {
            break;
        }
        delta_path = hashspill::finish(next.ok_or_else(|| super::internal("tclose"))?);
    }
    Ok(TCloseState::Disk {
        path: hashspill::finish(output),
        columns,
        reader: None,
    })
}

fn seed(
    ctx: &mut Ctx,
    columns: &[Layout],
    seen: &mut Radix,
    output: &mut hashspill::RunFile,
    delta: &mut hashspill::RunFile,
    template: &mut Option<Vec<Value>>,
    tuple: &Tuple,
) -> Result<()> {
    if template.is_none() {
        *template = Some(tuple.values().to_vec());
    }
    let key = encode_tuple(tuple)?;
    if !seen.contains(ctx, columns, &key, |stored| encode_tuple(stored))? {
        seen.insert(ctx, &key, tuple)?;
        output.write_tuple(tuple)?;
        delta.write_tuple(tuple)?;
    }
    Ok(())
}

fn make_pair(template: &[Value], from: u16, to: u16, start: &Value, end: &Value) -> Result<Tuple> {
    let mut values = template.to_vec();
    let from_at = usize::from(from);
    let to_at = usize::from(to);
    if from_at >= values.len() || to_at >= values.len() {
        return Err(super::internal("ordinal"));
    }
    values[from_at] = start.clone();
    values[to_at] = end.clone();
    Ok(Tuple::new(values))
}

fn is_memory(err: &Error) -> bool {
    matches!(err.kind, ErrorKind::Limits(LimitKind::Memory))
}

struct Radix {
    nodes: HashMap<Vec<u8>, BTreeMap<u8, PathBuf>>,
}

impl Radix {
    fn new() -> Self {
        Self {
            nodes: HashMap::new(),
        }
    }

    fn from_parts(parts: BTreeMap<u8, PathBuf>) -> Self {
        let mut nodes = HashMap::new();
        nodes.insert(Vec::new(), parts);
        Self { nodes }
    }

    fn insert(&mut self, ctx: &mut Ctx, key: &[u8], tuple: &Tuple) -> Result<()> {
        let mut prefix = Vec::new();
        loop {
            let depth = u32::try_from(prefix.len()).map_err(|_| super::internal("tclose"))?;
            if depth > hashspill::DEPTH_LIMIT {
                return Err(hashspill::exhausted());
            }
            let bucket = hashspill::bucket(key, depth);
            let next = child_prefix(&prefix, bucket);
            if self.nodes.contains_key(&next) {
                prefix = next;
                continue;
            }
            let node = self.nodes.entry(prefix).or_default();
            let path = if let Some(path) = node.get(&bucket) {
                path.clone()
            } else {
                let created = hashspill::finish(hashspill::create_run(ctx)?);
                node.insert(bucket, created.clone());
                created
            };
            append_tuple(&path, tuple)?;
            return Ok(());
        }
    }

    fn contains(
        &mut self,
        ctx: &mut Ctx,
        columns: &[Layout],
        key: &[u8],
        key_of: impl FnMut(&Tuple) -> Result<Vec<u8>>,
    ) -> Result<bool> {
        Ok(!self.lookup(ctx, columns, key, key_of)?.is_empty())
    }

    fn lookup(
        &mut self,
        ctx: &mut Ctx,
        columns: &[Layout],
        key: &[u8],
        mut key_of: impl FnMut(&Tuple) -> Result<Vec<u8>>,
    ) -> Result<Vec<Tuple>> {
        let mut prefix = Vec::new();
        loop {
            let depth = u32::try_from(prefix.len()).map_err(|_| super::internal("tclose"))?;
            let bucket = hashspill::bucket(key, depth);
            let next = child_prefix(&prefix, bucket);
            if self.nodes.contains_key(&next) {
                prefix = next;
                continue;
            }
            let path = self
                .nodes
                .get(&prefix)
                .and_then(|node| node.get(&bucket))
                .cloned();
            let Some(path) = path else {
                return Ok(Vec::new());
            };
            let (count, bytes) = hashspill::inspect(&path)?;
            if count == 0 {
                return Ok(Vec::new());
            }
            if count > 1 && bytes > hashspill::room(ctx) {
                if depth >= hashspill::DEPTH_LIMIT {
                    return Err(hashspill::exhausted());
                }
                let child = super::repartition(ctx, &path, columns, depth + 1, &mut key_of)?;
                let separated =
                    child.len() > 1 || super::keys_diverge(&path, columns, &mut key_of)?;
                if !separated {
                    return Err(hashspill::exhausted());
                }
                self.nodes.insert(next, child);
                prefix = child_prefix(&prefix, bucket);
                continue;
            }
            ctx.hash_used = ctx.hash_used.saturating_add(bytes);
            let read = hashspill::read_tuples(&path, columns);
            hashspill::release(ctx, bytes);
            let rows = read?;
            let mut matched = Vec::new();
            for tuple in rows {
                if key_of(&tuple)? == key {
                    matched.push(tuple);
                }
            }
            return Ok(matched);
        }
    }
}

fn child_prefix(prefix: &[u8], bucket: u8) -> Vec<u8> {
    let mut next = prefix.to_vec();
    next.push(bucket);
    next
}

fn append_tuple(path: &Path, tuple: &Tuple) -> Result<()> {
    let mut file = vfs::open_append(path)?;
    let encoded = encode_tuple(tuple)?;
    hashspill::write_encoded(&mut file, &encoded)?;
    Ok(())
}
