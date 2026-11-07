//! Clustered B+tree. Internal cell `i` is `(separator_i, left_child_i)`.
//!
//! A separator is the minimum key of the child to its right. Search sends an equal key
//! to that right child. Leaves chain through `next`. There are no parent pointers.
//! Overflow pages are kind 3 and hold the tail of a payload that does not fit the cell cap.

use std::collections::HashSet;

use crate::error::{ConstraintKind, Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_BTREE_DEPTH, MAX_ENCODED_KEY, MAX_TUPLE_BYTES};
use crate::storage::freelist::decode_trunk;
use crate::storage::hash;
use crate::storage::page::{seal, verify};
use crate::storage::pager::Pager;
use crate::storage::vfs::Storage;

const KIND_INTERNAL: u8 = 1;
const KIND_LEAF: u8 = 2;
const KIND_OVERFLOW: u8 = 3;
const FLAG_ROOT: u8 = 1;

const HEADER: usize = 32;
const TRAILER: usize = 8;
/// `key_len` + `payload_len` + `inline_len` + `overflow_page`.
const LEAF_FIXED: usize = 12;
/// `sep_len` + `child`.
const INTERNAL_FIXED: usize = 6;
const SLOT: usize = 2;

/// Create an empty leaf root.
pub(crate) fn create<S: Storage>(pager: &mut Pager<S>) -> Result<u32> {
    let id = pager.alloc()?;
    let mut leaf = Leaf {
        id,
        root: true,
        records: Vec::new(),
        next: 0,
        prev: 0,
        tuple_count: 0,
    };
    write_leaf(pager, &mut leaf)?;
    Ok(id)
}

/// Free every page of a tree, including overflow. The root page is freed too.
///
/// A distinct directory is freed by the hash module. Kind 4 stays a freelist trunk.
pub(crate) fn destroy<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<()> {
    if kind_of(pager, root)? == hash::KIND_DIRECTORY {
        return hash::destroy(pager, root);
    }
    destroy_at(pager, root, 0)
}

fn destroy_at<S: Storage>(pager: &mut Pager<S>, id: u32, depth: u32) -> Result<()> {
    if depth > MAX_BTREE_DEPTH {
        return Err(corrupt(id, "tree is deeper than 64"));
    }
    match kind_of(pager, id)? {
        KIND_LEAF => {
            let leaf = load_leaf(pager, id)?;
            for rec in &leaf.records {
                if rec.old_overflow != 0 {
                    free_chain(pager, rec.old_overflow)?;
                }
            }
            pager.free(id)
        }
        KIND_INTERNAL => {
            let node = load_internal(pager, id)?;
            for child in node.children {
                destroy_at(pager, child, depth + 1)?;
            }
            pager.free(id)
        }
        _ => Err(corrupt(id, "page is not a tree node")),
    }
}

/// Insert `key` or return [`ErrorKind::Constraint`] of kind `Key`. The root may move.
pub(crate) fn insert_unique<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    key: &[u8],
    payload: &[u8],
) -> Result<u32> {
    check_key(key)?;
    check_payload(payload)?;
    let (stack, mut leaf) = descend(pager, root, key)?;
    let index = match leaf
        .records
        .binary_search_by(|rec| rec.key.as_slice().cmp(key))
    {
        Ok(_) => return Err(duplicate()),
        Err(index) => index,
    };
    leaf.records.insert(
        index,
        Record {
            key: key.to_vec(),
            payload: payload.to_vec(),
            old_overflow: 0,
        },
    );
    let count = root_count(pager, root)?
        .checked_add(1)
        .ok_or_else(|| internal("tuple count"))?;
    let root = if fits_leaf(pager, &leaf)? {
        let root_leaf = stack.is_empty();
        leaf.root = root_leaf;
        leaf.tuple_count = if root_leaf { count } else { 0 };
        let id = leaf.id;
        write_leaf(pager, &mut leaf)?;
        if root_leaf { id } else { root }
    } else {
        let promoted = split_leaf(pager, &mut leaf)?;
        propagate(pager, root, stack, promoted, count)?
    };
    stamp(pager, root, count)?;
    Ok(root)
}

/// Remove `key`. A missing key is [`ErrorKind::Constraint`] of kind `Key`.
pub(crate) fn remove<S: Storage>(pager: &mut Pager<S>, root: u32, key: &[u8]) -> Result<u32> {
    let (stack, mut leaf) = descend(pager, root, key)?;
    let index = match leaf
        .records
        .binary_search_by(|rec| rec.key.as_slice().cmp(key))
    {
        Ok(index) => index,
        Err(_) => return Err(missing()),
    };
    let removed_min = index == 0;
    leaf.records.remove(index);
    let count = root_count(pager, root)?
        .checked_sub(1)
        .ok_or_else(|| internal("tuple count"))?;
    let root = if stack.is_empty() {
        leaf.root = true;
        leaf.tuple_count = count;
        let id = leaf.id;
        write_leaf(pager, &mut leaf)?;
        id
    } else if !underfull_leaf(pager, &leaf)? {
        write_leaf(pager, &mut leaf)?;
        if removed_min && let Some(rec) = leaf.records.first() {
            retarget(pager, &stack, &rec.key)?;
        }
        root
    } else {
        repair_leaf(pager, root, stack, leaf, removed_min)?
    };
    let root = shrink_root(pager, root)?;
    stamp(pager, root, count)?;
    Ok(root)
}

/// Payload of `key`, or `None` when the key is absent.
pub(crate) fn get<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    key: &[u8],
) -> Result<Option<Vec<u8>>> {
    let (_stack, leaf) = descend(pager, root, key)?;
    Ok(leaf
        .records
        .binary_search_by(|rec| rec.key.as_slice().cmp(key))
        .ok()
        .map(|index| leaf.records[index].payload.clone()))
}

/// Every record, in key order.
pub(crate) fn scan<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::new();
    visit_records(pager, root, |key, payload| {
        out.push((key.to_vec(), payload.to_vec()));
        Ok(true)
    })?;
    Ok(out)
}

/// Walk leaves from the left. `visit` returns `Ok(false)` to stop before later leaves.
pub(crate) fn visit_records<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    mut visit: impl FnMut(&[u8], &[u8]) -> Result<bool>,
) -> Result<()> {
    let mut id = leftmost(pager, root)?;
    let mut seen = HashSet::new();
    while id != 0 {
        if !seen.insert(id) {
            return Err(corrupt(id, "leaf chain cycles"));
        }
        let leaf = load_leaf(pager, id)?;
        for rec in &leaf.records {
            if !visit(&rec.key, &rec.payload)? {
                return Ok(());
            }
        }
        id = leaf.next;
    }
    Ok(())
}

/// Records whose memcomparable key starts with `prefix`, in key order.
///
/// A tuple-key encoding of a leading attribute prefix is a byte prefix of the full key.
/// The walk descends to that prefix and stops at the first key that does not have it.
/// `visit` returns `Ok(false)` to stop before later matches.
pub(crate) fn visit_prefix<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    prefix: &[u8],
    mut visit: impl FnMut(&[u8], &[u8]) -> Result<bool>,
) -> Result<()> {
    if prefix.is_empty() {
        return visit_records(pager, root, visit);
    }
    let mut range = open_range(pager, root, Some(prefix), true, Some(prefix), true)?;
    while let Some((key, payload)) = range.next(pager)? {
        if !visit(&key, &payload)? {
            return Ok(());
        }
    }
    Ok(())
}

/// Leaf walk from `start` through `end`.
///
/// `None` is unbounded. An exclusive start skips a key that is below `start` or that
/// has `start` as a byte prefix. An inclusive end keeps a key that has `end` as a
/// byte prefix, which is how a leading attribute prefix matches a longer tuple key.
/// The first key past `end` ends the walk. Later leaves are not read.
pub(crate) struct Range {
    leaf: Leaf,
    index: usize,
    start: Option<Vec<u8>>,
    start_inclusive: bool,
    end: Option<Vec<u8>>,
    end_inclusive: bool,
    /// The start bound has been satisfied. Later keys are at or past it.
    primed: bool,
    done: bool,
    seen: HashSet<u32>,
}

/// Position a [`Range`] on the first leaf that can hold `start`.
pub(crate) fn open_range<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    start: Option<&[u8]>,
    start_inclusive: bool,
    end: Option<&[u8]>,
    end_inclusive: bool,
) -> Result<Range> {
    let leaf = if let Some(start) = start {
        let (_stack, leaf) = descend(pager, root, start)?;
        leaf
    } else {
        let id = leftmost(pager, root)?;
        load_leaf(pager, id)?
    };
    let index = match start {
        Some(start) => leaf
            .records
            .partition_point(|rec| rec.key.as_slice() < start),
        None => 0,
    };
    let mut seen = HashSet::new();
    seen.insert(leaf.id);
    Ok(Range {
        leaf,
        index,
        start: start.map(Vec::from),
        start_inclusive,
        end: end.map(Vec::from),
        end_inclusive,
        primed: start.is_none() || start_inclusive,
        done: false,
        seen,
    })
}

impl Range {
    /// The next in-range record, or `None` after the end bound.
    pub(crate) fn next<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
    ) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if self.done {
            return Ok(None);
        }
        loop {
            if self.index >= self.leaf.records.len() {
                let id = self.leaf.next;
                if id == 0 {
                    self.done = true;
                    return Ok(None);
                }
                if !self.seen.insert(id) {
                    return Err(corrupt(id, "leaf chain cycles"));
                }
                self.leaf = load_leaf(pager, id)?;
                self.index = 0;
                continue;
            }
            let key = self.leaf.records[self.index].key.as_slice();
            if !self.primed {
                let skip = before_start(key, self.start.as_deref(), self.start_inclusive);
                if skip {
                    self.index += 1;
                    continue;
                }
                self.primed = true;
            }
            let key = self.leaf.records[self.index].key.as_slice();
            if past_end(key, self.end.as_deref(), self.end_inclusive) {
                self.done = true;
                return Ok(None);
            }
            let key = self.leaf.records[self.index].key.clone();
            let payload = self.leaf.records[self.index].payload.clone();
            self.index += 1;
            return Ok(Some((key, payload)));
        }
    }

    /// Leaves loaded so far, including one that held no selected key.
    #[cfg(test)]
    pub(crate) fn leaves(&self) -> usize {
        self.seen.len()
    }
}

fn before_start(key: &[u8], start: Option<&[u8]>, inclusive: bool) -> bool {
    let Some(start) = start else {
        return false;
    };
    if inclusive {
        key < start
    } else {
        key < start || key.starts_with(start)
    }
}

fn past_end(key: &[u8], end: Option<&[u8]>, inclusive: bool) -> bool {
    let Some(end) = end else {
        return false;
    };
    if inclusive {
        !(key.starts_with(end) || key <= end)
    } else {
        key >= end
    }
}

/// Records whose memcomparable key starts with `prefix`, in key order.
///
/// A tuple-key encoding of a leading attribute prefix is a byte prefix of the full key.
pub(crate) fn scan_prefix<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    prefix: &[u8],
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::new();
    visit_prefix(pager, root, prefix, |key, payload| {
        out.push((key.to_vec(), payload.to_vec()));
        Ok(true)
    })?;
    Ok(out)
}

/// A non-root page below 40% full, other than the single-cell waiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fanout {
    /// Page that is under full.
    pub page_id: u32,
    /// `leaf is underfull` or `internal page is underfull`.
    pub detail: &'static str,
}

/// Order, separators, fill, overflow chains, and `tuple_count`.
///
/// An underfull non-root page is still [`Error::Corruption`]. [`audit`] reports
/// that case without failing the walk.
pub(crate) fn check<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<()> {
    if kind_of(pager, root)? == hash::KIND_DIRECTORY {
        return hash::audit(pager, root);
    }
    let low = audit(pager, root)?;
    if let Some(fault) = low.first() {
        return Err(corrupt(fault.page_id, fault.detail));
    }
    Ok(())
}

/// The same walk as [`check`], with underfull pages returned instead of rejected.
pub(crate) fn audit<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<Vec<Fanout>> {
    if kind_of(pager, root)? == hash::KIND_DIRECTORY {
        hash::audit(pager, root)?;
        return Ok(Vec::new());
    }
    let page_size = page_size(pager)?;
    let mut freelist = HashSet::new();
    let mut head = pager.header()?.freelist_head;
    let mut trunks = HashSet::new();
    while head != 0 {
        if !trunks.insert(head) {
            return Err(corrupt(head, "freelist trunk cycles"));
        }
        freelist.insert(head);
        let image = page_bytes(pager, head)?;
        let trunk = decode_trunk(head, &image)?;
        for id in trunk.ids {
            freelist.insert(id);
        }
        head = trunk.next;
    }
    let mut seen = HashSet::new();
    let mut low = Vec::new();
    let count = walk(
        pager,
        root,
        None,
        None,
        true,
        0,
        &mut Audit {
            page_size,
            seen: &mut seen,
            freelist: &freelist,
            low: &mut low,
        },
    )?;
    if root_count(pager, root)? != count {
        return Err(corrupt(root, "tuple_count does not match the leaves"));
    }
    let mut id = leftmost(pager, root)?;
    let mut linked = HashSet::new();
    let mut prev = 0u32;
    let mut linked_count = 0u64;
    while id != 0 {
        if !linked.insert(id) {
            return Err(corrupt(id, "leaf chain cycles"));
        }
        let leaf = load_leaf(pager, id)?;
        if leaf.prev != prev {
            return Err(corrupt(id, "prev leaf does not match the chain"));
        }
        linked_count =
            linked_count.saturating_add(u64::try_from(leaf.records.len()).unwrap_or(u64::MAX));
        prev = id;
        id = leaf.next;
    }
    if linked_count != count {
        return Err(corrupt(root, "leaf chain does not cover the tree"));
    }
    Ok(low)
}

/// Leave two records on the first non-root leaf that has at least two.
///
/// Deletes repair underfull pages, so a check for low fanout cannot use `remove`.
#[cfg(test)]
pub(crate) fn plant_sparse_leaf<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<()> {
    if kind_of(pager, root)? == KIND_LEAF {
        return Err(internal("tree has no child page"));
    }
    let mut id = leftmost(pager, root)?;
    while id != 0 {
        let mut leaf = load_leaf(pager, id)?;
        if leaf.records.len() >= 2 {
            let dropped = leaf.records.len() - 2;
            for rec in leaf.records.drain(2..) {
                if rec.old_overflow != 0 {
                    free_chain(pager, rec.old_overflow)?;
                }
            }
            write_leaf(pager, &mut leaf)?;
            let count = root_count(pager, root)?
                .checked_sub(u64::try_from(dropped).unwrap_or(u64::MAX))
                .ok_or_else(|| internal("tuple count"))?;
            return stamp(pager, root, count);
        }
        id = leaf.next;
    }
    Err(internal("no leaf to thin"))
}

fn propagate<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    mut stack: Vec<Frame>,
    mut promoted: Promoted,
    count: u64,
) -> Result<u32> {
    while let Some(frame) = stack.pop() {
        match insert_internal(pager, frame.id, frame.slot, promoted)? {
            Some(next) => promoted = next,
            None => return Ok(root),
        }
    }
    make_root(pager, promoted, count)
}

fn insert_internal<S: Storage>(
    pager: &mut Pager<S>,
    id: u32,
    slot: usize,
    promoted: Promoted,
) -> Result<Option<Promoted>> {
    let mut node = load_internal(pager, id)?;
    if slot >= node.children.len() {
        return Err(corrupt(id, "split slot is outside the parent"));
    }
    node.children.insert(slot + 1, promoted.right);
    node.seps.insert(slot, promoted.sep);
    if fits_internal(pager, &node)? {
        write_internal(pager, &node)?;
        Ok(None)
    } else {
        Ok(Some(split_internal(pager, &mut node)?))
    }
}

fn make_root<S: Storage>(pager: &mut Pager<S>, promoted: Promoted, count: u64) -> Result<u32> {
    let id = pager.alloc()?;
    let node = Internal {
        id,
        root: true,
        children: vec![promoted.left, promoted.right],
        seps: vec![promoted.sep],
        tuple_count: count,
    };
    write_internal(pager, &node)?;
    Ok(id)
}

fn split_leaf<S: Storage>(pager: &mut Pager<S>, leaf: &mut Leaf) -> Result<Promoted> {
    let size = page_size(pager)?;
    let sizes = leaf_sizes(size, &leaf.records)?;
    let at = split_point(&sizes, size)?;
    let right_records = leaf.records.split_off(at);
    let sep = right_records
        .first()
        .ok_or_else(|| internal("btree split"))?
        .key
        .clone();
    let right_id = pager.alloc()?;
    let old_next = leaf.next;
    leaf.next = right_id;
    leaf.root = false;
    leaf.tuple_count = 0;
    let mut right = Leaf {
        id: right_id,
        root: false,
        records: right_records,
        next: old_next,
        prev: leaf.id,
        tuple_count: 0,
    };
    write_leaf(pager, leaf)?;
    write_leaf(pager, &mut right)?;
    if old_next != 0 {
        let mut next = load_leaf(pager, old_next)?;
        next.prev = right_id;
        write_leaf(pager, &mut next)?;
    }
    Ok(Promoted {
        left: leaf.id,
        sep,
        right: right_id,
    })
}

fn split_internal<S: Storage>(pager: &mut Pager<S>, node: &mut Internal) -> Result<Promoted> {
    let size = page_size(pager)?;
    let at = split_internal_at(&node.seps, size)?;
    let sep = node.seps[at - 1].clone();
    let right_children = node.children.split_off(at);
    let right_seps = node.seps.split_off(at);
    node.seps.pop().ok_or_else(|| internal("btree split"))?;
    node.root = false;
    node.tuple_count = 0;
    let right_id = pager.alloc()?;
    let right = Internal {
        id: right_id,
        root: false,
        children: right_children,
        seps: right_seps,
        tuple_count: 0,
    };
    write_internal(pager, node)?;
    write_internal(pager, &right)?;
    Ok(Promoted {
        left: node.id,
        sep,
        right: right_id,
    })
}

fn repair_leaf<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    mut stack: Vec<Frame>,
    mut leaf: Leaf,
    min_changed: bool,
) -> Result<u32> {
    let Some(frame) = stack.pop() else {
        return Err(internal("btree stack"));
    };
    let mut parent = load_internal(pager, frame.id)?;
    let slot = frame.slot;
    let freed = try_borrow_or_merge_leaf(pager, &mut parent, slot, &mut leaf)?;
    let survived = !matches!(freed, Some(id) if id == leaf.id);
    if survived
        && slot > 0
        && let Some(rec) = leaf.records.first()
    {
        let Some(sep) = parent.seps.get_mut(slot - 1) else {
            return Err(internal("btree separator"));
        };
        *sep = rec.key.clone();
    }
    let lift = if survived && slot == 0 && min_changed {
        leaf.records.first().map(|rec| rec.key.clone())
    } else {
        None
    };
    write_internal(pager, &parent)?;
    if let Some(id) = freed {
        pager.free(id)?;
    }
    if let Some(min) = &lift {
        retarget(pager, &stack, min)?;
    }
    if freed.is_some() {
        repair_internal(pager, root, stack, parent.id)
    } else {
        Ok(root)
    }
}

/// Point the nearest ancestor separator at `min_key`.
///
/// A separator is the minimum of the child to its right. Slot 0 has no separator
/// in that parent, so the change keeps climbing while the node stays leftmost.
fn retarget<S: Storage>(pager: &mut Pager<S>, stack: &[Frame], min_key: &[u8]) -> Result<()> {
    for frame in stack.iter().rev() {
        if frame.slot == 0 {
            continue;
        }
        let mut parent = load_internal(pager, frame.id)?;
        let Some(sep) = parent.seps.get_mut(frame.slot - 1) else {
            return Err(internal("btree separator"));
        };
        if sep.as_slice() == min_key {
            return Ok(());
        }
        *sep = min_key.to_vec();
        return write_internal(pager, &parent);
    }
    Ok(())
}

/// `Some` is the page merged away. The caller writes `parent`, then frees it.
fn try_borrow_or_merge_leaf<S: Storage>(
    pager: &mut Pager<S>,
    parent: &mut Internal,
    slot: usize,
    leaf: &mut Leaf,
) -> Result<Option<u32>> {
    if slot + 1 < parent.children.len() {
        let sep_at = slot;
        let right_id = parent.children[slot + 1];
        let mut right = load_leaf(pager, right_id)?;
        if can_spare_leaf(pager, &right, false)? {
            let moved = right.records.remove(0);
            leaf.records.push(moved);
            let Some(new_min) = right.records.first() else {
                return Err(internal("btree borrow"));
            };
            parent.seps[sep_at] = new_min.key.clone();
            write_leaf(pager, leaf)?;
            write_leaf(pager, &mut right)?;
            return Ok(None);
        }
        if can_merge_leaf(pager, leaf, &right)? {
            merge_leaf(pager, leaf, &mut right)?;
            parent.children.remove(slot + 1);
            parent.seps.remove(sep_at);
            return Ok(Some(right_id));
        }
    }
    if slot > 0 {
        let sep_at = slot - 1;
        let mut left = load_leaf(pager, parent.children[slot - 1])?;
        if can_spare_leaf(pager, &left, true)? {
            let moved = left.records.pop().ok_or_else(|| internal("btree borrow"))?;
            parent.seps[sep_at] = moved.key.clone();
            leaf.records.insert(0, moved);
            write_leaf(pager, &mut left)?;
            write_leaf(pager, leaf)?;
            return Ok(None);
        }
        if can_merge_leaf(pager, &left, leaf)? {
            let gone = leaf.id;
            merge_leaf(pager, &mut left, leaf)?;
            parent.children.remove(slot);
            parent.seps.remove(sep_at);
            return Ok(Some(gone));
        }
    }
    write_leaf(pager, leaf)?;
    Ok(None)
}

fn merge_leaf<S: Storage>(pager: &mut Pager<S>, left: &mut Leaf, right: &mut Leaf) -> Result<()> {
    let next = right.next;
    left.records.append(&mut right.records);
    left.next = next;
    write_leaf(pager, left)?;
    if next != 0 {
        let mut followed = load_leaf(pager, next)?;
        followed.prev = left.id;
        write_leaf(pager, &mut followed)?;
    }
    Ok(())
}

fn repair_internal<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    mut stack: Vec<Frame>,
    id: u32,
) -> Result<u32> {
    let mut node = load_internal(pager, id)?;
    if node.seps.is_empty() && node.children.len() == 1 {
        let child = node.children[0];
        if let Some(frame) = stack.pop() {
            let mut parent = load_internal(pager, frame.id)?;
            parent.children[frame.slot] = child;
            write_internal(pager, &parent)?;
            pager.free(id)?;
            return repair_internal(pager, root, stack, parent.id);
        }
        pager.free(id)?;
        return Ok(child);
    }
    if stack.is_empty() || !underfull_internal(pager, &node)? {
        write_internal(pager, &node)?;
        return Ok(if stack.is_empty() { id } else { root });
    }
    let Some(frame) = stack.pop() else {
        return Err(internal("btree stack"));
    };
    let mut parent = load_internal(pager, frame.id)?;
    let freed = try_borrow_or_merge_internal(pager, &mut parent, frame.slot, &mut node)?;
    write_internal(pager, &parent)?;
    if let Some(gone) = freed {
        pager.free(gone)?;
        return repair_internal(pager, root, stack, parent.id);
    }
    Ok(root)
}

fn try_borrow_or_merge_internal<S: Storage>(
    pager: &mut Pager<S>,
    parent: &mut Internal,
    slot: usize,
    node: &mut Internal,
) -> Result<Option<u32>> {
    if slot + 1 < parent.children.len() {
        let right_id = parent.children[slot + 1];
        let mut right = load_internal(pager, right_id)?;
        if right.children.len() >= 2 && spare_internal(pager, &right, false)? {
            let moved = right.children.remove(0);
            let new_sep = right.seps.remove(0);
            let Some(boundary) = parent.seps.get(slot) else {
                return Err(internal("btree separator"));
            };
            node.seps.push(boundary.clone());
            node.children.push(moved);
            parent.seps[slot] = new_sep;
            write_internal(pager, node)?;
            write_internal(pager, &right)?;
            return Ok(None);
        }
        if can_merge_internal(pager, node, &parent.seps[slot], &right)? {
            let between = parent.seps[slot].clone();
            node.seps.push(between);
            node.seps.append(&mut right.seps);
            node.children.append(&mut right.children);
            write_internal(pager, node)?;
            parent.children.remove(slot + 1);
            parent.seps.remove(slot);
            return Ok(Some(right_id));
        }
    }
    if slot > 0 {
        let mut left = load_internal(pager, parent.children[slot - 1])?;
        if left.children.len() >= 2 && spare_internal(pager, &left, true)? {
            let moved = left
                .children
                .pop()
                .ok_or_else(|| internal("btree borrow"))?;
            let new_sep = left.seps.pop().ok_or_else(|| internal("btree borrow"))?;
            let Some(boundary) = parent.seps.get(slot - 1) else {
                return Err(internal("btree separator"));
            };
            node.children.insert(0, moved);
            node.seps.insert(0, boundary.clone());
            parent.seps[slot - 1] = new_sep;
            write_internal(pager, &left)?;
            write_internal(pager, node)?;
            return Ok(None);
        }
        if can_merge_internal(pager, &left, &parent.seps[slot - 1], node)? {
            let between = parent.seps[slot - 1].clone();
            left.seps.push(between);
            left.seps.append(&mut node.seps);
            left.children.append(&mut node.children);
            write_internal(pager, &left)?;
            parent.children.remove(slot);
            parent.seps.remove(slot - 1);
            return Ok(Some(node.id));
        }
    }
    write_internal(pager, node)?;
    Ok(None)
}

fn shrink_root<S: Storage>(pager: &mut Pager<S>, id: u32) -> Result<u32> {
    if kind_of(pager, id)? != KIND_INTERNAL {
        return Ok(id);
    }
    let node = load_internal(pager, id)?;
    if node.seps.is_empty() && node.children.len() == 1 {
        let child = node.children[0];
        pager.free(id)?;
        Ok(child)
    } else {
        Ok(id)
    }
}

fn descend<S: Storage>(pager: &mut Pager<S>, root: u32, key: &[u8]) -> Result<(Vec<Frame>, Leaf)> {
    let mut id = root;
    let mut stack = Vec::new();
    for _ in 0..MAX_BTREE_DEPTH {
        match kind_of(pager, id)? {
            KIND_LEAF => return Ok((stack, load_leaf(pager, id)?)),
            KIND_INTERNAL => {
                let node = load_internal(pager, id)?;
                let slot = child_slot(&node.seps, key);
                let child = *node
                    .children
                    .get(slot)
                    .ok_or_else(|| corrupt(id, "child slot is missing"))?;
                stack.push(Frame { id, slot });
                id = child;
            }
            _ => return Err(corrupt(id, "page is not a tree node")),
        }
    }
    Err(corrupt(id, "tree is deeper than 64"))
}

fn leftmost<S: Storage>(pager: &mut Pager<S>, mut id: u32) -> Result<u32> {
    for _ in 0..MAX_BTREE_DEPTH {
        if kind_of(pager, id)? == KIND_LEAF {
            return Ok(id);
        }
        let node = load_internal(pager, id)?;
        id = *node
            .children
            .first()
            .ok_or_else(|| corrupt(id, "internal page has no child"))?;
    }
    Err(corrupt(id, "tree is deeper than 64"))
}

fn child_slot(seps: &[Vec<u8>], key: &[u8]) -> usize {
    seps.iter()
        .position(|sep| key < sep.as_slice())
        .unwrap_or(seps.len())
}

fn stamp<S: Storage>(pager: &mut Pager<S>, id: u32, count: u64) -> Result<()> {
    match kind_of(pager, id)? {
        KIND_LEAF => {
            let mut leaf = load_leaf(pager, id)?;
            leaf.root = true;
            leaf.tuple_count = count;
            write_leaf(pager, &mut leaf)
        }
        KIND_INTERNAL => {
            let mut node = load_internal(pager, id)?;
            node.root = true;
            node.tuple_count = count;
            write_internal(pager, &node)
        }
        _ => Err(corrupt(id, "root is not a tree page")),
    }
}

struct Frame {
    id: u32,
    slot: usize,
}

struct Promoted {
    left: u32,
    sep: Vec<u8>,
    right: u32,
}

struct Record {
    key: Vec<u8>,
    payload: Vec<u8>,
    old_overflow: u32,
}

struct Leaf {
    id: u32,
    root: bool,
    records: Vec<Record>,
    next: u32,
    prev: u32,
    tuple_count: u64,
}

struct Internal {
    id: u32,
    root: bool,
    children: Vec<u32>,
    seps: Vec<Vec<u8>>,
    tuple_count: u64,
}

fn write_leaf<S: Storage>(pager: &mut Pager<S>, leaf: &mut Leaf) -> Result<()> {
    let size = page_size(pager)?;
    let mut bodies = Vec::with_capacity(leaf.records.len());
    let mut heads = Vec::with_capacity(leaf.records.len());
    for rec in &leaf.records {
        let inline = inline_of(size, rec.key.len(), rec.payload.len())?;
        let head = if inline < rec.payload.len() {
            write_overflow(pager, &rec.payload[inline..])?
        } else {
            0
        };
        let mut body = Vec::with_capacity(LEAF_FIXED + rec.key.len() + inline);
        push_u16(&mut body, u16_len(rec.key.len())?);
        body.extend_from_slice(&rec.key);
        push_u32(&mut body, u32_len(rec.payload.len())?);
        push_u16(&mut body, u16_len(inline)?);
        body.extend_from_slice(&rec.payload[..inline]);
        push_u32(&mut body, head);
        bodies.push(body);
        heads.push(head);
    }
    let page = pack_page(
        size,
        leaf.id,
        PackedHeader {
            kind: KIND_LEAF,
            root: leaf.root,
            right: leaf.next,
            prev: leaf.prev,
            count: leaf.tuple_count,
        },
        &bodies,
    )?;
    pager.write_page(leaf.id, page)?;
    for (rec, head) in leaf.records.iter_mut().zip(heads) {
        if rec.old_overflow != 0 {
            free_chain(pager, rec.old_overflow)?;
        }
        rec.old_overflow = head;
    }
    Ok(())
}

fn write_internal<S: Storage>(pager: &mut Pager<S>, node: &Internal) -> Result<()> {
    if node.children.len() != node.seps.len() + 1 || node.children.is_empty() {
        return Err(internal("internal shape"));
    }
    let size = page_size(pager)?;
    let mut bodies = Vec::with_capacity(node.seps.len());
    for (index, sep) in node.seps.iter().enumerate() {
        let mut body = Vec::with_capacity(INTERNAL_FIXED + sep.len());
        push_u16(&mut body, u16_len(sep.len())?);
        body.extend_from_slice(sep);
        push_u32(&mut body, node.children[index]);
        bodies.push(body);
    }
    let right = *node
        .children
        .last()
        .ok_or_else(|| internal("internal shape"))?;
    let page = pack_page(
        size,
        node.id,
        PackedHeader {
            kind: KIND_INTERNAL,
            root: node.root,
            right,
            prev: 0,
            count: node.tuple_count,
        },
        &bodies,
    )?;
    pager.write_page(node.id, page)
}

fn load_leaf<S: Storage>(pager: &mut Pager<S>, id: u32) -> Result<Leaf> {
    let page = page_bytes(pager, id)?;
    let header = read_header(id, &page)?;
    if header.kind != KIND_LEAF {
        return Err(corrupt(id, "page is not a leaf"));
    }
    let cells = read_cells(id, &page, header.slots)?;
    let mut records = Vec::with_capacity(cells.len());
    for cell in cells {
        let mut cursor = Reader::new(id, &cell);
        let key_len = usize::from(cursor.u16()?);
        let key = cursor.take(key_len)?.to_vec();
        let payload_len = usize::try_from(cursor.u32()?)
            .map_err(|_| corrupt(id, "payload length does not fit"))?;
        let inline_len = usize::from(cursor.u16()?);
        if payload_len > MAX_TUPLE_BYTES || inline_len > payload_len || key_len > MAX_ENCODED_KEY {
            return Err(corrupt(id, "leaf cell is outside the caps"));
        }
        let inline = cursor.take(inline_len)?.to_vec();
        let overflow = cursor.u32()?;
        cursor.finish()?;
        let mut payload = inline;
        if overflow == 0 {
            if payload.len() != payload_len {
                return Err(corrupt(id, "leaf payload is short"));
            }
        } else {
            payload.extend(read_overflow(pager, overflow, payload_len - payload.len())?);
        }
        records.push(Record {
            key,
            payload,
            old_overflow: overflow,
        });
    }
    Ok(Leaf {
        id,
        root: header.root,
        records,
        next: header.right,
        prev: header.prev,
        tuple_count: header.count,
    })
}

fn load_internal<S: Storage>(pager: &mut Pager<S>, id: u32) -> Result<Internal> {
    let page = page_bytes(pager, id)?;
    let header = read_header(id, &page)?;
    if header.kind != KIND_INTERNAL {
        return Err(corrupt(id, "page is not internal"));
    }
    if header.prev != 0 {
        return Err(corrupt(id, "internal page has a previous leaf"));
    }
    let cells = read_cells(id, &page, header.slots)?;
    let mut children = Vec::with_capacity(cells.len() + 1);
    let mut seps = Vec::with_capacity(cells.len());
    for cell in cells {
        let mut cursor = Reader::new(id, &cell);
        let sep_len = usize::from(cursor.u16()?);
        if sep_len > MAX_ENCODED_KEY {
            return Err(corrupt(id, "separator is outside the key cap"));
        }
        seps.push(cursor.take(sep_len)?.to_vec());
        children.push(cursor.u32()?);
        cursor.finish()?;
    }
    if header.right == 0 {
        return Err(corrupt(id, "internal page has no right child"));
    }
    children.push(header.right);
    Ok(Internal {
        id,
        root: header.root,
        children,
        seps,
        tuple_count: header.count,
    })
}

fn write_overflow<S: Storage>(pager: &mut Pager<S>, bytes: &[u8]) -> Result<u32> {
    let size = page_size(pager)? as usize;
    let cap = size - HEADER - TRAILER;
    if cap == 0 {
        return Err(internal("overflow capacity"));
    }
    let mut chunks = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let n = rest.len().min(cap);
        chunks.push(&rest[..n]);
        rest = &rest[n..];
    }
    let mut ids = Vec::with_capacity(chunks.len());
    for _ in &chunks {
        ids.push(pager.alloc()?);
    }
    for (index, chunk) in chunks.iter().enumerate() {
        let mut page = vec![0u8; size];
        page[0] = KIND_OVERFLOW;
        let next = ids.get(index + 1).copied().unwrap_or(0);
        write_at(&mut page, 12, &next.to_le_bytes())?;
        let start = HEADER;
        page.get_mut(start..start + chunk.len())
            .ok_or_else(|| internal("overflow slot"))?
            .copy_from_slice(chunk);
        seal(ids[index], &mut page)?;
        pager.write_page(ids[index], page)?;
    }
    ids.first()
        .copied()
        .ok_or_else(|| internal("overflow chain"))
}

fn read_overflow<S: Storage>(
    pager: &mut Pager<S>,
    mut id: u32,
    mut need: usize,
) -> Result<Vec<u8>> {
    let cap = page_size(pager)? as usize - HEADER - TRAILER;
    let mut out = Vec::with_capacity(need);
    let mut seen = HashSet::new();
    while need > 0 {
        if id == 0 || !seen.insert(id) || out.len() + need > MAX_TUPLE_BYTES {
            return Err(corrupt(id, "overflow chain is truncated or cyclic"));
        }
        let page = page_bytes(pager, id)?;
        verify(id, &page)?;
        if page.first().copied() != Some(KIND_OVERFLOW) {
            return Err(corrupt(id, "overflow chain left the chain"));
        }
        let next = u32::from_le_bytes(read_array(&page, 12)?);
        let take = need.min(cap);
        let start = HEADER;
        let chunk = page
            .get(start..start + take)
            .ok_or_else(|| corrupt(id, "overflow page is short"))?;
        out.extend_from_slice(chunk);
        need -= take;
        if (need == 0 && next != 0) || (need > 0 && next == 0) {
            return Err(corrupt(id, "overflow chain does not match the payload"));
        }
        id = next;
    }
    Ok(out)
}

fn free_chain<S: Storage>(pager: &mut Pager<S>, mut id: u32) -> Result<()> {
    let mut seen = HashSet::new();
    while id != 0 {
        if !seen.insert(id) || seen.len() > 1024 {
            return Err(corrupt(id, "overflow chain cycles"));
        }
        let page = page_bytes(pager, id)?;
        verify(id, &page)?;
        if page.first().copied() != Some(KIND_OVERFLOW) {
            return Err(corrupt(id, "overflow chain left the chain"));
        }
        let next = u32::from_le_bytes(read_array(&page, 12)?);
        pager.free(id)?;
        id = next;
    }
    Ok(())
}

struct Header {
    kind: u8,
    root: bool,
    slots: usize,
    right: u32,
    prev: u32,
    count: u64,
}

fn read_header(id: u32, page: &[u8]) -> Result<Header> {
    verify(id, page)?;
    let flags = page
        .get(1)
        .copied()
        .ok_or_else(|| corrupt(id, "page header is truncated"))?;
    if flags & !FLAG_ROOT != 0 {
        return Err(corrupt(id, "page flags are unknown"));
    }
    let root = flags & FLAG_ROOT == FLAG_ROOT;
    let slots = usize::from(u16::from_le_bytes(read_array(page, 2)?));
    if read_u32(page, 16)? != 0 || read_u32(page, 20)? != 0 {
        return Err(corrupt(id, "reserved header is not zero"));
    }
    let count = read_u64(page, 24)?;
    if !root && count != 0 {
        return Err(corrupt(id, "tuple_count is set on a non-root"));
    }
    Ok(Header {
        kind: page[0],
        root,
        slots,
        right: read_u32(page, 8)?,
        prev: read_u32(page, 12)?,
        count,
    })
}

fn read_cells(id: u32, page: &[u8], slots: usize) -> Result<Vec<Vec<u8>>> {
    let dir_end = HEADER + slots * SLOT;
    if dir_end > page.len().saturating_sub(TRAILER) {
        return Err(corrupt(id, "slot directory does not fit"));
    }
    let mut ranges = Vec::with_capacity(slots);
    for index in 0..slots {
        let offset = usize::from(u16::from_le_bytes(read_array(page, HEADER + index * SLOT)?));
        if offset < dir_end || offset >= page.len() - TRAILER {
            return Err(corrupt(id, "cell offset is outside the page body"));
        }
        ranges.push(offset);
    }
    let mut order: Vec<usize> = (0..slots).collect();
    order.sort_by_key(|index| ranges[*index]);
    let mut cells = vec![Vec::new(); slots];
    for (pos, index) in order.iter().enumerate() {
        let start = ranges[*index];
        let end = order
            .get(pos + 1)
            .map(|next| ranges[*next])
            .unwrap_or(page.len() - TRAILER);
        if end < start {
            return Err(corrupt(id, "cells overlap"));
        }
        cells[*index] = page[start..end].to_vec();
    }
    Ok(cells)
}

struct PackedHeader {
    kind: u8,
    root: bool,
    right: u32,
    prev: u32,
    count: u64,
}

fn pack_page(page_size: u32, id: u32, header: PackedHeader, cells: &[Vec<u8>]) -> Result<Vec<u8>> {
    let size = page_size as usize;
    let usable = usable(page_size);
    let occupied: usize = cells.iter().map(|cell| SLOT + cell.len()).sum();
    if occupied > usable {
        return Err(internal("btree page"));
    }
    let mut page = vec![0u8; size];
    page[0] = header.kind;
    page[1] = if header.root { FLAG_ROOT } else { 0 };
    write_at(&mut page, 2, &u16_len(cells.len())?.to_le_bytes())?;
    let mut cursor = size - TRAILER;
    let mut offsets = Vec::with_capacity(cells.len());
    for cell in cells.iter().rev() {
        cursor = cursor
            .checked_sub(cell.len())
            .ok_or_else(|| internal("btree page"))?;
        offsets.push(cursor);
        page.get_mut(cursor..cursor + cell.len())
            .ok_or_else(|| internal("btree page"))?
            .copy_from_slice(cell);
    }
    offsets.reverse();
    let dir_end = HEADER + cells.len() * SLOT;
    if cursor < dir_end {
        return Err(internal("btree page"));
    }
    for (index, offset) in offsets.iter().enumerate() {
        write_at(
            &mut page,
            HEADER + index * SLOT,
            &u16_len(*offset)?.to_le_bytes(),
        )?;
    }
    let free = u16_len(cursor - dir_end)?;
    write_at(&mut page, 4, &u16_len(cursor)?.to_le_bytes())?;
    write_at(&mut page, 6, &free.to_le_bytes())?;
    write_at(&mut page, 8, &header.right.to_le_bytes())?;
    write_at(&mut page, 12, &header.prev.to_le_bytes())?;
    let stored = if header.root { header.count } else { 0 };
    write_at(&mut page, 24, &stored.to_le_bytes())?;
    seal(id, &mut page)?;
    Ok(page)
}

struct Audit<'a> {
    page_size: u32,
    seen: &'a mut HashSet<u32>,
    freelist: &'a HashSet<u32>,
    low: &'a mut Vec<Fanout>,
}

fn walk<S: Storage>(
    pager: &mut Pager<S>,
    id: u32,
    low: Option<&[u8]>,
    high: Option<&[u8]>,
    is_root: bool,
    depth: u32,
    audit: &mut Audit<'_>,
) -> Result<u64> {
    if depth > MAX_BTREE_DEPTH {
        return Err(corrupt(id, "tree is deeper than 64"));
    }
    if id == 0 || audit.freelist.contains(&id) || !audit.seen.insert(id) {
        return Err(corrupt(id, "tree page is missing, free, or repeated"));
    }
    match kind_of(pager, id)? {
        KIND_LEAF => {
            let leaf = load_leaf(pager, id)?;
            if leaf.root != is_root {
                return Err(corrupt(id, "root flag does not match the catalog root"));
            }
            let sizes = leaf_sizes(audit.page_size, &leaf.records)?;
            if !is_root
                && underfull(audit.page_size, leaf_occupied(&sizes))
                && leaf.records.len() != 1
            {
                audit.low.push(Fanout {
                    page_id: id,
                    detail: "leaf is underfull",
                });
            }
            let mut previous: Option<&[u8]> = None;
            for rec in &leaf.records {
                if let Some(prev) = previous {
                    if rec.key.as_slice() <= prev {
                        return Err(corrupt(id, "leaf keys are not ordered"));
                    }
                } else if let Some(bound) = low
                    && rec.key.as_slice() < bound
                {
                    return Err(corrupt(id, "leaf key is outside its separator"));
                }
                if high.is_some_and(|bound| rec.key.as_slice() >= bound) {
                    return Err(corrupt(id, "leaf key is outside its separator"));
                }
                if rec.old_overflow != 0 {
                    let inline = inline_of(audit.page_size, rec.key.len(), rec.payload.len())?;
                    read_overflow(pager, rec.old_overflow, rec.payload.len() - inline)?;
                    mark_chain(pager, rec.old_overflow, audit.seen, audit.freelist)?;
                }
                previous = Some(&rec.key);
            }
            u64::try_from(leaf.records.len()).map_err(|_| internal("tuple count"))
        }
        KIND_INTERNAL => {
            let node = load_internal(pager, id)?;
            if node.root != is_root {
                return Err(corrupt(id, "root flag does not match the catalog root"));
            }
            if !is_root && underfull_internal(pager, &node)? && node.seps.len() != 1 {
                audit.low.push(Fanout {
                    page_id: id,
                    detail: "internal page is underfull",
                });
            }
            let mut count = 0u64;
            for index in 0..node.children.len() {
                let child_low = if index == 0 {
                    low
                } else {
                    Some(node.seps[index - 1].as_slice())
                };
                let child_high = if index + 1 == node.children.len() {
                    high
                } else {
                    Some(node.seps[index].as_slice())
                };
                if index > 0 {
                    let min = min_key(pager, node.children[index])?;
                    if min.as_slice() != node.seps[index - 1].as_slice() {
                        return Err(corrupt(id, "separator is not the child minimum"));
                    }
                }
                count = count
                    .checked_add(walk(
                        pager,
                        node.children[index],
                        child_low,
                        child_high,
                        false,
                        depth + 1,
                        audit,
                    )?)
                    .ok_or_else(|| internal("tuple count"))?;
            }
            Ok(count)
        }
        _ => Err(corrupt(id, "page is not a tree node")),
    }
}

fn min_key<S: Storage>(pager: &mut Pager<S>, id: u32) -> Result<Vec<u8>> {
    let leaf_id = leftmost(pager, id)?;
    let leaf = load_leaf(pager, leaf_id)?;
    leaf.records
        .first()
        .map(|rec| rec.key.clone())
        .ok_or_else(|| corrupt(id, "child has no minimum key"))
}

fn mark_chain<S: Storage>(
    pager: &mut Pager<S>,
    mut id: u32,
    seen: &mut HashSet<u32>,
    freelist: &HashSet<u32>,
) -> Result<()> {
    let mut guard = HashSet::new();
    while id != 0 {
        if freelist.contains(&id) || !seen.insert(id) || !guard.insert(id) {
            return Err(corrupt(id, "overflow page is free, shared, or cyclic"));
        }
        let page = page_bytes(pager, id)?;
        id = u32::from_le_bytes(read_array(&page, 12)?);
    }
    Ok(())
}

fn fits_leaf<S: Storage>(pager: &mut Pager<S>, leaf: &Leaf) -> Result<bool> {
    let size = page_size(pager)?;
    Ok(leaf_occupied(&leaf_sizes(size, &leaf.records)?) <= usable(size))
}

fn fits_internal<S: Storage>(pager: &mut Pager<S>, node: &Internal) -> Result<bool> {
    let size = page_size(pager)?;
    Ok(internal_occupied(&node.seps)? <= usable(size))
}

fn underfull_leaf<S: Storage>(pager: &mut Pager<S>, leaf: &Leaf) -> Result<bool> {
    let size = page_size(pager)?;
    Ok(underfull(
        size,
        leaf_occupied(&leaf_sizes(size, &leaf.records)?),
    ))
}

fn underfull_internal<S: Storage>(pager: &mut Pager<S>, node: &Internal) -> Result<bool> {
    let size = page_size(pager)?;
    Ok(underfull(size, internal_occupied(&node.seps)?))
}

fn can_spare_leaf<S: Storage>(pager: &mut Pager<S>, leaf: &Leaf, drop_last: bool) -> Result<bool> {
    if leaf.records.len() < 2 {
        return Ok(false);
    }
    let size = page_size(pager)?;
    let mut sizes = leaf_sizes(size, &leaf.records)?;
    if drop_last {
        sizes.pop();
    } else {
        sizes.remove(0);
    }
    Ok(!underfull(size, leaf_occupied(&sizes)))
}

fn can_merge_leaf<S: Storage>(pager: &mut Pager<S>, left: &Leaf, right: &Leaf) -> Result<bool> {
    let size = page_size(pager)?;
    let mut records = left.records.iter().chain(right.records.iter());
    let mut occupied = 0usize;
    for rec in records.by_ref() {
        let inline = inline_of(size, rec.key.len(), rec.payload.len())?;
        occupied = occupied.saturating_add(SLOT + LEAF_FIXED + rec.key.len() + inline);
    }
    Ok(occupied <= usable(size))
}

fn spare_internal<S: Storage>(
    pager: &mut Pager<S>,
    node: &Internal,
    drop_last: bool,
) -> Result<bool> {
    if node.seps.is_empty() {
        return Ok(false);
    }
    let size = page_size(pager)?;
    let rest = if drop_last {
        &node.seps[..node.seps.len() - 1]
    } else {
        &node.seps[1..]
    };
    Ok(!underfull(size, internal_occupied(rest)?))
}

fn can_merge_internal<S: Storage>(
    pager: &mut Pager<S>,
    left: &Internal,
    between: &[u8],
    right: &Internal,
) -> Result<bool> {
    let size = page_size(pager)?;
    let mut seps = left.seps.clone();
    seps.push(between.to_vec());
    seps.extend(right.seps.iter().cloned());
    Ok(internal_occupied(&seps)? <= usable(size))
}

fn leaf_sizes(page_size: u32, records: &[Record]) -> Result<Vec<usize>> {
    let mut sizes = Vec::with_capacity(records.len());
    for rec in records {
        let inline = inline_of(page_size, rec.key.len(), rec.payload.len())?;
        sizes.push(SLOT + LEAF_FIXED + rec.key.len() + inline);
    }
    Ok(sizes)
}

fn leaf_occupied(sizes: &[usize]) -> usize {
    sizes.iter().sum()
}

fn internal_occupied(seps: &[Vec<u8>]) -> Result<usize> {
    let mut total = 0usize;
    for sep in seps {
        total = total
            .checked_add(SLOT + INTERNAL_FIXED + sep.len())
            .ok_or_else(|| internal("page size"))?;
    }
    Ok(total)
}

fn inline_of(page_size: u32, key_len: usize, payload_len: usize) -> Result<usize> {
    let cap = usable(page_size) * 2 / 5;
    let fixed = LEAF_FIXED + key_len;
    if fixed > cap {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::Memory),
            format!(
                "encoded key is {key_len} bytes; the on-page cap is {}",
                cap.saturating_sub(LEAF_FIXED)
            ),
        ));
    }
    Ok(payload_len.min(cap - fixed))
}

fn split_point(sizes: &[usize], page_size: u32) -> Result<usize> {
    choose_split(sizes.len(), page_size, |at| {
        let left: usize = sizes[..at].iter().sum();
        let right: usize = sizes[at..].iter().sum();
        (left, right)
    })
}

fn split_internal_at(seps: &[Vec<u8>], page_size: u32) -> Result<usize> {
    let children = seps.len() + 1;
    choose_split(children, page_size, |at| {
        // The promoted separator sits between the sides, so each side keeps one.
        if at < 2 || at >= seps.len() {
            return (usize::MAX, usize::MAX);
        }
        let left = internal_occupied(&seps[..at - 1]).unwrap_or(usize::MAX);
        let right = internal_occupied(&seps[at..]).unwrap_or(usize::MAX);
        (left, right)
    })
}

fn choose_split(n: usize, page_size: u32, side: impl Fn(usize) -> (usize, usize)) -> Result<usize> {
    if n < 2 {
        return Err(internal("btree split"));
    }
    let limit = usable(page_size);
    let target = limit * 2 / 5;
    let mut balanced = None;
    let mut fallback = None;
    for at in 1..n {
        let (left, right) = side(at);
        if left > limit || right > limit {
            continue;
        }
        let imbalance = left.abs_diff(right);
        if left >= target && right >= target {
            let replace = balanced.is_none_or(|(_, best)| imbalance < best);
            if replace {
                balanced = Some((at, imbalance));
            }
        }
        let replace = fallback.is_none_or(|(_, best)| imbalance < best);
        if replace {
            fallback = Some((at, imbalance));
        }
    }
    balanced
        .or(fallback)
        .map(|(at, _)| at)
        .ok_or_else(|| internal("btree split"))
}

fn underfull(page_size: u32, occupied: usize) -> bool {
    occupied < usable(page_size) * 2 / 5
}

fn usable(page_size: u32) -> usize {
    page_size as usize - HEADER - TRAILER
}

fn kind_of<S: Storage>(pager: &mut Pager<S>, id: u32) -> Result<u8> {
    let page = page_bytes(pager, id)?;
    verify(id, &page)?;
    page.first()
        .copied()
        .ok_or_else(|| corrupt(id, "page is empty"))
}

/// `tuple_count` stored on the root page.
pub(crate) fn tuple_count<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<u64> {
    if kind_of(pager, root)? == hash::KIND_DIRECTORY {
        return hash::group_count(pager, root);
    }
    root_count(pager, root)
}

fn root_count<S: Storage>(pager: &mut Pager<S>, id: u32) -> Result<u64> {
    let page = page_bytes(pager, id)?;
    let header = read_header(id, &page)?;
    if !header.root {
        return Err(corrupt(id, "tuple_count is not on the root"));
    }
    Ok(header.count)
}

fn page_size<S: Storage>(pager: &mut Pager<S>) -> Result<u32> {
    Ok(pager.header()?.page_size)
}

fn page_bytes<S: Storage>(pager: &mut Pager<S>, id: u32) -> Result<Vec<u8>> {
    Ok(pager.get(id)?.bytes.clone())
}

fn check_key(key: &[u8]) -> Result<()> {
    if key.len() > MAX_ENCODED_KEY {
        Err(Error::new(
            ErrorKind::Limits(LimitKind::Memory),
            format!(
                "encoded key is {} bytes; the maximum is {MAX_ENCODED_KEY}",
                key.len()
            ),
        ))
    } else {
        Ok(())
    }
}

fn check_payload(payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_TUPLE_BYTES {
        Err(Error::new(
            ErrorKind::TupleTooLarge {
                bytes: payload.len(),
            },
            format!(
                "tuple is {} bytes; the maximum is {MAX_TUPLE_BYTES}",
                payload.len()
            ),
        ))
    } else {
        Ok(())
    }
}

fn duplicate() -> Error {
    Error::new(
        ErrorKind::Constraint {
            name: "key".to_owned(),
            kind: ConstraintKind::Key,
        },
        "duplicate key",
    )
}

fn missing() -> Error {
    Error::new(
        ErrorKind::Constraint {
            name: "key".to_owned(),
            kind: ConstraintKind::Key,
        },
        "key is not in the tree",
    )
}

fn corrupt(page_id: u32, message: impl Into<String>) -> Error {
    Error::new(
        ErrorKind::Corruption {
            page_id: Some(page_id),
        },
        message,
    )
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

fn u16_len(len: usize) -> Result<u16> {
    u16::try_from(len).map_err(|_| {
        Error::new(
            ErrorKind::Internal("btree width"),
            "length did not fit in u16",
        )
    })
}

fn u32_len(len: usize) -> Result<u32> {
    u32::try_from(len).map_err(|_| too_big(len))
}

fn too_big(bytes: usize) -> Error {
    Error::new(
        ErrorKind::TupleTooLarge { bytes },
        format!("tuple is {bytes} bytes; the maximum is {MAX_TUPLE_BYTES}"),
    )
}

fn push_u16(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn write_at(page: &mut [u8], offset: usize, bytes: &[u8]) -> Result<()> {
    let Some(slot) = page.get_mut(offset..offset + bytes.len()) else {
        return Err(internal("btree page"));
    };
    slot.copy_from_slice(bytes);
    Ok(())
}

fn read_u32(page: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(read_array(page, offset)?))
}

fn read_u64(page: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(read_array(page, offset)?))
}

fn read_array<const N: usize>(page: &[u8], offset: usize) -> Result<[u8; N]> {
    let Some(bytes) = page.get(offset..offset + N) else {
        return Err(corrupt(0, "page header is truncated"));
    };
    let mut buf = [0u8; N];
    buf.copy_from_slice(bytes);
    Ok(buf)
}

struct Reader<'a> {
    id: u32,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(id: u32, bytes: &'a [u8]) -> Self {
        Self { id, bytes, pos: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let Some(end) = self.pos.checked_add(len) else {
            return Err(corrupt(self.id, "cell is truncated"));
        };
        let Some(slice) = self.bytes.get(self.pos..end) else {
            return Err(corrupt(self.id, "cell is truncated"));
        };
        self.pos = end;
        Ok(slice)
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().map_err(|_| internal("width"))?,
        ))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| internal("width"))?,
        ))
    }

    fn finish(&self) -> Result<()> {
        if self.pos != self.bytes.len() {
            Err(corrupt(self.id, "cell has trailing bytes"))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::codec::encode_key;
    use crate::storage::pager::PagerOptions;
    use crate::storage::vfs::SimDisk;
    use crate::value::Value;

    fn fresh() -> Pager<SimDisk> {
        Pager::create(SimDisk::new(), PagerOptions::default()).expect("create")
    }

    fn ikey(value: i64) -> Vec<u8> {
        encode_key(&Value::Int(value)).expect("key")
    }

    fn crash_open(pager: Pager<SimDisk>) -> Pager<SimDisk> {
        let mut disk = pager.into_storage();
        disk.crash();
        Pager::open(disk, PagerOptions::default()).expect("recover")
    }

    #[test]
    fn keys_one_two_three_split_with_separator_two() {
        let mut pager = fresh();
        let mut root = create(&mut pager).expect("root");
        let big = vec![0xAB; 2000];
        let small = vec![0xCD; 878];
        root = insert_unique(&mut pager, root, &ikey(1), &big).expect("1");
        root = insert_unique(&mut pager, root, &ikey(2), &big).expect("2");
        root = insert_unique(&mut pager, root, &ikey(3), &small).expect("3");
        let node = load_internal(&mut pager, root).expect("internal root");
        assert_eq!(node.seps, vec![ikey(2)]);
        let left = load_leaf(&mut pager, node.children[0]).expect("left");
        let right = load_leaf(&mut pager, node.children[1]).expect("right");
        assert_eq!(left.records.len(), 1);
        assert_eq!(left.records[0].key, ikey(1));
        assert_eq!(
            right
                .records
                .iter()
                .map(|rec| rec.key.clone())
                .collect::<Vec<_>>(),
            vec![ikey(2), ikey(3)]
        );
        assert_eq!(
            get(&mut pager, root, &ikey(1)).expect("get").as_deref(),
            Some(big.as_slice())
        );
        assert_eq!(
            get(&mut pager, root, &ikey(3)).expect("get").as_deref(),
            Some(small.as_slice())
        );
        check(&mut pager, root).expect("check");
    }

    #[test]
    fn a_split_commit_survives_crash_and_an_uncommitted_split_does_not() {
        let mut pager = fresh();
        let mut root = create(&mut pager).expect("root");
        let big = vec![0x11; 2000];
        root = insert_unique(&mut pager, root, &ikey(1), &big).expect("1");
        root = insert_unique(&mut pager, root, &ikey(2), &big).expect("2");
        pager.commit_frames().expect("commit pair");
        let committed = root;
        root = insert_unique(&mut pager, root, &ikey(3), &vec![0x22; 878]).expect("3");
        assert_ne!(root, committed);
        let mut pager = crash_open(pager);
        assert!(
            get(&mut pager, committed, &ikey(3))
                .expect("absent")
                .is_none()
        );
        assert_eq!(
            get(&mut pager, committed, &ikey(1))
                .expect("kept")
                .expect("1")
                .len(),
            2000
        );
        assert!(
            get(&mut pager, committed, &ikey(2))
                .expect("kept")
                .is_some()
        );

        let mut pager = fresh();
        let mut root = create(&mut pager).expect("root");
        root = insert_unique(&mut pager, root, &ikey(1), &big).expect("1");
        root = insert_unique(&mut pager, root, &ikey(2), &big).expect("2");
        root = insert_unique(&mut pager, root, &ikey(3), &vec![0x22; 878]).expect("3");
        pager.commit_frames().expect("commit split");
        let mut pager = crash_open(pager);
        assert_eq!(
            get(&mut pager, root, &ikey(2))
                .expect("2")
                .expect("payload")
                .len(),
            2000
        );
        assert!(get(&mut pager, root, &ikey(3)).expect("3").is_some());
        check(&mut pager, root).expect("check");
    }

    #[test]
    fn overflow_roundtrips_and_delete_shrinks_the_root() {
        let mut pager = fresh();
        let mut root = create(&mut pager).expect("root");
        let payload = vec![0x7E; 6000];
        root = insert_unique(&mut pager, root, &ikey(5), &payload).expect("insert");
        assert_eq!(
            get(&mut pager, root, &ikey(5))
                .expect("get")
                .expect("payload"),
            payload
        );
        pager.commit_frames().expect("commit");
        let mut pager = crash_open(pager);
        assert_eq!(
            get(&mut pager, root, &ikey(5))
                .expect("get")
                .expect("payload"),
            payload
        );

        let big = vec![0xAB; 2000];
        root = insert_unique(&mut pager, root, &ikey(1), &big).expect("1");
        root = insert_unique(&mut pager, root, &ikey(2), &big).expect("2");
        root = insert_unique(&mut pager, root, &ikey(3), &vec![0xCD; 878]).expect("3");
        assert_eq!(kind_of(&mut pager, root).expect("kind"), KIND_INTERNAL);
        root = remove(&mut pager, root, &ikey(3)).expect("del 3");
        root = remove(&mut pager, root, &ikey(2)).expect("del 2");
        root = remove(&mut pager, root, &ikey(1)).expect("del 1");
        assert_eq!(kind_of(&mut pager, root).expect("kind"), KIND_LEAF);
        let rows = scan(&mut pager, root).expect("scan");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, ikey(5));
        check(&mut pager, root).expect("check");
        let err = insert_unique(&mut pager, root, &ikey(5), &payload).expect_err("dup");
        assert!(matches!(
            err.kind,
            ErrorKind::Constraint {
                kind: ConstraintKind::Key,
                ..
            }
        ));
    }

    #[test]
    fn many_keys_split_an_internal_page_and_delete_empties_the_tree() {
        let mut pager = fresh();
        let mut root = create(&mut pager).expect("root");
        let payload = vec![0x44; 400];
        for n in 0..20 {
            let mut key = vec![0x01; 998];
            key.extend_from_slice(&(n as u16).to_be_bytes());
            root = insert_unique(&mut pager, root, &key, &payload).expect("insert");
        }
        check(&mut pager, root).expect("check");
        assert_eq!(kind_of(&mut pager, root).expect("kind"), KIND_INTERNAL);
        let rows = scan(&mut pager, root).expect("scan");
        assert_eq!(rows.len(), 20);
        for pair in rows.windows(2) {
            assert!(pair[0].0 < pair[1].0);
        }
        for n in 0..20 {
            let mut key = vec![0x01; 998];
            key.extend_from_slice(&(n as u16).to_be_bytes());
            root = remove(&mut pager, root, &key).expect("delete");
        }
        assert!(scan(&mut pager, root).expect("empty").is_empty());
        check(&mut pager, root).expect("empty check");
        assert_eq!(kind_of(&mut pager, root).expect("leaf"), KIND_LEAF);
    }

    fn walk(
        pager: &mut Pager<SimDisk>,
        root: u32,
        start: Option<&[u8]>,
        start_inclusive: bool,
        end: Option<&[u8]>,
        end_inclusive: bool,
    ) -> (Vec<Vec<u8>>, usize) {
        let mut range =
            open_range(pager, root, start, start_inclusive, end, end_inclusive).expect("range");
        let mut keys = Vec::new();
        while let Some((key, _)) = range.next(pager).expect("next") {
            keys.push(key);
        }
        (keys, range.leaves())
    }

    #[test]
    fn a_bounded_walk_seeks_and_stops() {
        let mut pager = fresh();
        let mut root = create(&mut pager).expect("root");
        let big = vec![0xAB; 2000];
        for n in 1..=6 {
            root = insert_unique(&mut pager, root, &ikey(n), &big).expect("insert");
        }
        let (keys, leaves) = walk(&mut pager, root, None, true, None, true);
        assert_eq!(keys, (1..=6).map(ikey).collect::<Vec<_>>());
        assert!(leaves > 1, "full walk read {leaves} leaves");

        let (keys, tail) = walk(&mut pager, root, Some(&ikey(6)), true, Some(&ikey(6)), true);
        assert_eq!(keys, vec![ikey(6)]);
        assert!(tail < leaves, "last key read {tail} of {leaves} leaves");

        let (keys, low) = walk(&mut pager, root, None, true, Some(&ikey(2)), false);
        assert_eq!(keys, vec![ikey(1)]);
        assert!(low < leaves, "low range read {low} of {leaves} leaves");

        let (keys, _) = walk(
            &mut pager,
            root,
            Some(&ikey(2)),
            false,
            Some(&ikey(5)),
            true,
        );
        assert_eq!(keys, vec![ikey(3), ikey(4), ikey(5)]);
    }

    #[test]
    fn an_inclusive_end_keeps_a_key_extension() {
        let mut pager = fresh();
        let mut root = create(&mut pager).expect("root");
        let payload = vec![0x11; 4];
        for key in [b"a".as_slice(), b"ab", b"b", b"ba", b"c"] {
            root = insert_unique(&mut pager, root, key, &payload).expect("insert");
        }
        let (keys, _) = walk(&mut pager, root, Some(b"b"), true, Some(b"b"), true);
        assert_eq!(keys, vec![b"b".to_vec(), b"ba".to_vec()]);
        let (keys, _) = walk(&mut pager, root, Some(b"b"), false, None, true);
        assert_eq!(keys, vec![b"c".to_vec()]);
    }
}
