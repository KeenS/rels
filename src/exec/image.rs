//! Image probes for `TUPLE` in relation position.
//!
//! A recognized `MATCHING TUPLE` uses an index prefix, a hash of the stored
//! tuples, or the whole operand when nothing is shared. Anything else is left
//! to the interpreter, which loads stored relations through the same host.
//! Returned image tuples spend fuel after duplicate removal. An empty image
//! spends none. `EXISTS` spends one unit only when a tuple is found.

use std::collections::{BTreeMap, HashMap};

use crate::error::Result;
use crate::logical::{Bound, ImagePlan, RelId, TypeEnv, image_plan};
use crate::storage::btree;
use crate::storage::codec::{encode_tuple, encode_tuple_key};
use crate::storage::hash;
use crate::storage::pager::Pager;
use crate::storage::spill::decode_stored_tuple;
use crate::storage::vfs::Storage;
use crate::value::{Heading, RelationValue, Tuple, Value};

use super::hashspill;
use super::interpret::{Hosted, RelHost};
use super::ops::{
    self, Ctx, ExecIndex, ExecRel, ImageSpill, charge, internal, remember, slot, stored, tuple_from,
};

/// `ctx.types` is moved out for the call and written back before the result is returned.
pub(super) fn with_store<S: Storage, T>(
    pager: &mut Pager<S>,
    ctx: &mut Ctx,
    body: impl FnOnce(&mut TypeEnv, &[Value], &mut dyn RelHost) -> Result<T>,
) -> Result<T> {
    let params = ctx.params.clone();
    let mut types = std::mem::replace(&mut ctx.types, TypeEnv::new());
    let outcome = {
        let mut host = StoreHost { pager, ctx };
        body(&mut types, &params, &mut host)
    };
    ctx.types = types;
    outcome
}

enum Prepared {
    Mem(HashMap<Vec<u8>, Vec<Tuple>>),
    Disk(ImageSpill),
}

struct StoreHost<'a, S: Storage> {
    pager: &'a mut Pager<S>,
    ctx: &'a mut Ctx,
}

impl<S: Storage> RelHost for StoreHost<'_, S> {
    fn image(
        &mut self,
        bound: &Bound,
        _heading: &Heading,
        tuple: &Tuple,
        exists_only: bool,
    ) -> Result<Option<Hosted>> {
        let Some(plan) = image_plan(bound) else {
            return Ok(None);
        };
        if exists_only {
            return Ok(Some(Hosted::Exists(self.probe_exists(&plan, tuple)?)));
        }
        let stored_rows = self.matching_tuples(&plan, tuple)?;
        let mut projected = Vec::with_capacity(stored_rows.len());
        for row in &stored_rows {
            projected.push(project_stored(&plan, row)?);
        }
        let relation = RelationValue::try_new(bound.heading.clone(), projected)?;
        for _ in 0..relation.len() {
            charge(self.ctx)?;
        }
        Ok(Some(Hosted::Rows(relation)))
    }

    fn relation(&mut self, id: RelId, heading: &Heading) -> Result<RelationValue> {
        if let Some(cached) = self.ctx.loaded.get(&id) {
            return Ok(cached.clone());
        }
        let rows = self.scan_rel(id)?;
        let relation = RelationValue::try_new(heading.clone(), rows)?;
        for _ in 0..relation.len() {
            charge(self.ctx)?;
        }
        self.ctx.loaded.insert(id, relation.clone());
        Ok(relation)
    }

    fn with_rel(&mut self, slot: u16) -> Result<Option<RelationValue>> {
        Ok(self.ctx.withs.get(usize::from(slot)).cloned().flatten())
    }

    fn with_stack(&mut self) -> Vec<RelationValue> {
        let mut out = Vec::new();
        for slot in &self.ctx.withs {
            match slot {
                Some(value) => out.push(value.clone()),
                None => break,
            }
        }
        out
    }
}

impl<S: Storage> StoreHost<'_, S> {
    fn probe_exists(&mut self, plan: &ImagePlan, outer: &Tuple) -> Result<bool> {
        let pairs = stored_pairs(plan)?;
        let hit = if pairs.is_empty() {
            !self.full_tuples(plan.rel)?.is_empty()
        } else {
            let rel = stored(self.ctx, plan.rel)?;
            let needed = pair_ords(&pairs);
            if let Some(index) = prefix_index(self.pager, &rel, &needed)? {
                self.index_hit(&rel, &index, outer, &pairs)?
            } else {
                !self.hash_tuples(plan.rel, &pairs, outer)?.is_empty()
            }
        };
        if hit {
            charge(self.ctx)?;
        }
        Ok(hit)
    }

    fn matching_tuples(&mut self, plan: &ImagePlan, outer: &Tuple) -> Result<Vec<Tuple>> {
        let pairs = stored_pairs(plan)?;
        if pairs.is_empty() {
            return self.full_tuples(plan.rel);
        }
        let rel = stored(self.ctx, plan.rel)?;
        let needed = pair_ords(&pairs);
        if let Some(index) = prefix_index(self.pager, &rel, &needed)? {
            self.index_tuples(&rel, &index, outer, &pairs)
        } else {
            self.hash_tuples(plan.rel, &pairs, outer)
        }
    }

    fn index_hit(
        &mut self,
        rel: &ExecRel,
        index: &ExecIndex,
        outer: &Tuple,
        pairs: &[(u16, u16)],
    ) -> Result<bool> {
        let prefix = index_prefix(outer, index, pairs)?;
        let mut payload = None;
        btree::visit_prefix(self.pager, index.root, &prefix, |_key, body| {
            payload = Some(body.to_vec());
            Ok(false)
        })?;
        let Some(payload) = payload else {
            return Ok(false);
        };
        let _found = tuple_from(rel, index.clustered, self.pager, &payload)?;
        Ok(true)
    }

    fn index_tuples(
        &mut self,
        rel: &ExecRel,
        index: &ExecIndex,
        outer: &Tuple,
        pairs: &[(u16, u16)],
    ) -> Result<Vec<Tuple>> {
        let prefix = index_prefix(outer, index, pairs)?;
        let records = btree::scan_prefix(self.pager, index.root, &prefix)?;
        let mut rows = Vec::with_capacity(records.len());
        for (_key, payload) in records {
            rows.push(tuple_from(rel, index.clustered, self.pager, &payload)?);
        }
        Ok(rows)
    }

    fn hash_tuples(
        &mut self,
        rel: RelId,
        pairs: &[(u16, u16)],
        outer: &Tuple,
    ) -> Result<Vec<Tuple>> {
        let ords = pair_ords(pairs);
        let outer_key = values_key(
            outer,
            &pairs.iter().map(|(_, ord)| *ord).collect::<Vec<_>>(),
        )?;
        let cache_key = (rel, ords.clone());
        if let Some(groups) = self.ctx.image_groups.get(&cache_key) {
            return Ok(groups.get(&outer_key).cloned().unwrap_or_default());
        }
        if self.ctx.image_spills.contains_key(&cache_key) {
            return self.lookup_spill(cache_key, &outer_key);
        }
        match self.prepare_groups(rel, &ords)? {
            Prepared::Mem(groups) => {
                let rows = groups.get(&outer_key).cloned().unwrap_or_default();
                self.ctx.image_groups.insert(cache_key, groups);
                Ok(rows)
            }
            Prepared::Disk(spill) => {
                self.ctx.image_spills.insert(cache_key.clone(), spill);
                self.lookup_spill(cache_key, &outer_key)
            }
        }
    }

    fn prepare_groups(&mut self, rel: RelId, ords: &[u16]) -> Result<Prepared> {
        let decoded = self.scan_rel(rel)?;
        if decoded.len() <= 1 {
            let mut groups: HashMap<Vec<u8>, Vec<Tuple>> = HashMap::new();
            for tuple in decoded {
                let key = values_key(&tuple, ords)?;
                let payload = encode_tuple(&tuple)?.len();
                self.ctx.hash_used = self
                    .ctx
                    .hash_used
                    .saturating_add(key.len().saturating_add(payload));
                groups.entry(key).or_default().push(tuple);
            }
            return Ok(Prepared::Mem(groups));
        }
        let mut groups: HashMap<Vec<u8>, Vec<Tuple>> = HashMap::new();
        let mut held = 0usize;
        for tuple in &decoded {
            let key = values_key(tuple, ords)?;
            let payload = encode_tuple(tuple)?.len();
            let bytes = if groups.contains_key(&key) {
                payload
            } else {
                key.len().saturating_add(payload)
            };
            if held.saturating_add(bytes) > hashspill::room(self.ctx) {
                hashspill::release(self.ctx, held);
                return Ok(Prepared::Disk(self.spill_image(rel, ords, &decoded)?));
            }
            remember(self.ctx, bytes)?;
            held = held.saturating_add(bytes);
            groups.entry(key).or_default().push(tuple.clone());
        }
        Ok(Prepared::Mem(groups))
    }

    fn spill_image(&mut self, rel: RelId, ords: &[u16], rows: &[Tuple]) -> Result<ImageSpill> {
        let columns = stored(self.ctx, rel)?.columns.clone();
        let mut files = BTreeMap::new();
        for tuple in rows {
            let key = values_key(tuple, ords)?;
            ops::write_bucket(self.ctx, &mut files, hashspill::bucket(&key, 0), tuple)?;
        }
        let mut nodes = HashMap::new();
        nodes.insert(Vec::new(), ops::finish_buckets(files));
        Ok(ImageSpill {
            columns,
            ords: ords.to_vec(),
            nodes,
        })
    }

    fn lookup_spill(
        &mut self,
        cache_key: (RelId, Vec<u16>),
        outer_key: &[u8],
    ) -> Result<Vec<Tuple>> {
        let mut prefix = Vec::new();
        loop {
            let depth = u32::try_from(prefix.len()).map_err(|_| internal("image"))?;
            let bucket = hashspill::bucket(outer_key, depth);
            let path = self
                .ctx
                .image_spills
                .get(&cache_key)
                .and_then(|spill| spill.nodes.get(&prefix))
                .and_then(|node| node.get(&bucket))
                .cloned();
            let Some(path) = path else {
                return Ok(Vec::new());
            };
            let (count, bytes) = hashspill::inspect(&path)?;
            if count == 0 {
                return Ok(Vec::new());
            }
            let (columns, ords) = {
                let spill = self
                    .ctx
                    .image_spills
                    .get(&cache_key)
                    .ok_or_else(|| internal("image"))?;
                (spill.columns.clone(), spill.ords.clone())
            };
            if count > 1 && bytes > hashspill::room(self.ctx) {
                if depth >= hashspill::DEPTH_LIMIT {
                    return Err(hashspill::exhausted());
                }
                let child = ops::repartition(self.ctx, &path, &columns, depth + 1, |tuple| {
                    values_key(tuple, &ords)
                })?;
                let separated = child.len() > 1
                    || ops::keys_diverge(&path, &columns, |tuple| values_key(tuple, &ords))?;
                if !separated {
                    return Err(hashspill::exhausted());
                }
                prefix.push(bucket);
                self.ctx
                    .image_spills
                    .get_mut(&cache_key)
                    .ok_or_else(|| internal("image"))?
                    .nodes
                    .insert(prefix.clone(), child);
                continue;
            }
            self.ctx.hash_used = self.ctx.hash_used.saturating_add(bytes);
            let rows = hashspill::read_tuples(&path, &columns)?;
            hashspill::release(self.ctx, bytes);
            let mut matched = Vec::new();
            for tuple in rows {
                if values_key(&tuple, &ords)? == outer_key {
                    matched.push(tuple);
                }
            }
            return Ok(matched);
        }
    }

    fn full_tuples(&mut self, rel: RelId) -> Result<Vec<Tuple>> {
        if let Some(rows) = self.ctx.image_full.get(&rel) {
            return Ok(rows.clone());
        }
        let rows = self.scan_rel(rel)?;
        self.ctx.image_full.insert(rel, rows.clone());
        Ok(rows)
    }

    fn scan_rel(&mut self, id: RelId) -> Result<Vec<Tuple>> {
        let rel = stored(self.ctx, id)?;
        let columns = rel.columns.clone();
        let root = rel.root;
        let mut payloads = Vec::new();
        btree::visit_records(self.pager, root, |_key, payload| {
            payloads.push(payload.to_vec());
            Ok(true)
        })?;
        let mut rows = Vec::with_capacity(payloads.len());
        for payload in &payloads {
            rows.push(decode_stored_tuple(self.pager, payload, &columns)?);
        }
        Ok(rows)
    }
}

fn prefix_index<S: Storage>(
    pager: &mut Pager<S>,
    rel: &ExecRel,
    needed: &[u16],
) -> Result<Option<ExecIndex>> {
    let k = needed.len();
    if k == 0 {
        return Ok(None);
    }
    let mut best: Option<ExecIndex> = None;
    for index in &rel.indexes {
        if index.attrs.len() < k || !same_set(&index.attrs[..k], needed) {
            continue;
        }
        if hash::is_distinct(pager, index.root)? {
            continue;
        }
        let replace = match &best {
            None => true,
            Some(current) => {
                (index.clustered && !current.clustered)
                    || (index.clustered == current.clustered && index.id < current.id)
            }
        };
        if replace {
            best = Some(index.clone());
        }
    }
    Ok(best)
}

fn index_prefix(outer: &Tuple, index: &ExecIndex, pairs: &[(u16, u16)]) -> Result<Vec<u8>> {
    let mut values = Vec::with_capacity(pairs.len());
    for stored_ord in index.attrs.iter().take(pairs.len()) {
        let (_, outer_ord) = pairs
            .iter()
            .find(|(stored, _)| stored == stored_ord)
            .ok_or_else(|| internal("image"))?;
        values.push(slot(outer, *outer_ord)?.clone());
    }
    encode_tuple_key(&values)
}

fn project_stored(plan: &ImagePlan, stored_tuple: &Tuple) -> Result<Tuple> {
    let mut values = Vec::with_capacity(plan.to_stored.len());
    for ord in &plan.to_stored {
        values.push(slot(stored_tuple, *ord)?.clone());
    }
    let mut tuple = Tuple::new(values);
    for keep in &plan.projects {
        let mut next = Vec::with_capacity(keep.len());
        for ord in keep {
            next.push(slot(&tuple, *ord)?.clone());
        }
        tuple = Tuple::new(next);
    }
    Ok(tuple)
}

/// `(stored ordinal, outer ordinal)`, sorted by the stored ordinal.
fn stored_pairs(plan: &ImagePlan) -> Result<Vec<(u16, u16)>> {
    let mut pairs = Vec::with_capacity(plan.on.len());
    for (left, outer) in &plan.on {
        let stored_ord = plan
            .to_stored
            .get(usize::from(*left))
            .copied()
            .ok_or_else(|| internal("image"))?;
        pairs.push((stored_ord, *outer));
    }
    pairs.sort_by_key(|(stored_ord, _)| *stored_ord);
    Ok(pairs)
}

fn pair_ords(pairs: &[(u16, u16)]) -> Vec<u16> {
    pairs.iter().map(|(stored_ord, _)| *stored_ord).collect()
}

fn values_key(tuple: &Tuple, ords: &[u16]) -> Result<Vec<u8>> {
    let mut values = Vec::with_capacity(ords.len());
    for ord in ords {
        values.push(slot(tuple, *ord)?.clone());
    }
    encode_tuple_key(&values)
}

fn same_set(left: &[u16], right: &[u16]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut left = left.to_vec();
    let mut right = right.to_vec();
    left.sort_unstable();
    right.sort_unstable();
    left == right
}
