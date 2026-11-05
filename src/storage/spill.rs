//! Nested relations that do not fit in the parent tuple.
//!
//! A tuple that encodes under [`MAX_TUPLE_BYTES`] stays inline. When it does not,
//! every nested relation is written as its own B+tree and the parent stores
//! [`TAG_REL_REF`] plus that tree's root. If the parent still does not fit, those
//! trees are destroyed and the error is [`ErrorKind::TupleTooLarge`]. Pure
//! `decode_tuple` rejects tag 10. Keys stay inline. Nesting depth stays 4.

use std::collections::HashSet;

use crate::error::{Error, ErrorKind, Result};
use crate::limits::MAX_TUPLE_BYTES;
use crate::storage::btree;
use crate::storage::codec::{self, Layout, RelLoader, collect_rel_refs};
use crate::storage::pager::Pager;
use crate::storage::vfs::Storage;
use crate::value::{RelationValue, Tuple};

/// Encode a user tuple for a leaf payload, spilling nested relations when needed.
pub(crate) fn encode_stored_tuple<S: Storage>(
    pager: &mut Pager<S>,
    tuple: &Tuple,
) -> Result<Vec<u8>> {
    let mut roots = Vec::new();
    let depth = codec::stored_tuple_depth()?;
    encode_stored_at(pager, tuple, depth, &mut roots)
}

/// Decode a leaf payload, following relation roots.
pub(crate) fn decode_stored_tuple<S: Storage>(
    pager: &mut Pager<S>,
    bytes: &[u8],
    columns: &[Layout],
) -> Result<Tuple> {
    let mut loader = Loader {
        pager,
        seen: HashSet::new(),
    };
    codec::decode_tuple_with(bytes, columns, &mut loader)
}

/// Free relation trees referenced by one leaf payload. The payload's own pages stay.
pub(crate) fn release_payload<S: Storage>(
    pager: &mut Pager<S>,
    bytes: &[u8],
    columns: &[Layout],
) -> Result<()> {
    let mut found = Vec::new();
    collect_rel_refs(bytes, columns, &mut found)?;
    let mut seen = HashSet::new();
    let mut index = 0;
    while index < found.len() {
        let (root, columns) = found[index].clone();
        index += 1;
        if root == 0 || !seen.insert(root) {
            return Err(cycle(root));
        }
        let mut payloads = Vec::new();
        btree::visit_records(pager, root, |_key, payload| {
            payloads.push(payload.to_vec());
            Ok(true)
        })?;
        for payload in &payloads {
            collect_rel_refs(payload, &columns, &mut found)?;
        }
    }
    for root in seen {
        btree::destroy(pager, root)?;
    }
    Ok(())
}

/// Free relation trees referenced by every payload of a clustered tree.
pub(crate) fn release_clustered<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    columns: &[Layout],
) -> Result<()> {
    let mut payloads = Vec::new();
    btree::visit_records(pager, root, |_key, payload| {
        payloads.push(payload.to_vec());
        Ok(true)
    })?;
    for payload in &payloads {
        release_payload(pager, payload, columns)?;
    }
    Ok(())
}

fn encode_stored_at<S: Storage>(
    pager: &mut Pager<S>,
    tuple: &Tuple,
    depth: u32,
    roots: &mut Vec<u32>,
) -> Result<Vec<u8>> {
    match codec::encode_tuple_at(tuple, depth, &mut |_, _| Ok(None)) {
        Ok(bytes) => Ok(bytes),
        Err(err) if is_too_large(&err) => encode_spilled(pager, tuple, depth, roots),
        Err(err) => Err(err),
    }
}

fn encode_spilled<S: Storage>(
    pager: &mut Pager<S>,
    tuple: &Tuple,
    depth: u32,
    roots: &mut Vec<u32>,
) -> Result<Vec<u8>> {
    let mark = roots.len();
    let encoded = codec::encode_tuple_at(tuple, depth, &mut |relation, rel_depth| {
        spill_relation(pager, relation, rel_depth, roots)
    });
    match encoded {
        Ok(bytes) if bytes.len() <= MAX_TUPLE_BYTES => Ok(bytes),
        Ok(bytes) => {
            abandon(pager, roots, mark)?;
            Err(too_large(bytes.len()))
        }
        Err(err) => {
            abandon(pager, roots, mark)?;
            Err(err)
        }
    }
}

fn spill_relation<S: Storage>(
    pager: &mut Pager<S>,
    relation: &RelationValue,
    depth: u32,
    roots: &mut Vec<u32>,
) -> Result<Option<u32>> {
    let root = btree::create(pager)?;
    if root == 0 {
        return Err(Error::new(
            ErrorKind::Internal("relation tree"),
            "root page is zero",
        ));
    }
    let slot = roots.len();
    roots.push(root);
    let mut ordinal = 0u32;
    for tuple in relation.iter() {
        let payload = encode_stored_at(pager, tuple, depth, roots)?;
        let key = ordinal.to_be_bytes();
        ordinal = ordinal.checked_add(1).ok_or_else(|| {
            Error::new(
                ErrorKind::Internal("relation cardinality"),
                "tuple count overflowed",
            )
        })?;
        let root = btree::insert_unique(pager, roots[slot], &key, &payload)?;
        roots[slot] = root;
    }
    Ok(Some(roots[slot]))
}

fn abandon<S: Storage>(pager: &mut Pager<S>, roots: &mut Vec<u32>, mark: usize) -> Result<()> {
    let created = roots.split_off(mark);
    let mut seen = HashSet::new();
    for root in created.into_iter().rev() {
        if root != 0 && seen.insert(root) {
            btree::destroy(pager, root)?;
        }
    }
    Ok(())
}

struct Loader<'a, S> {
    pager: &'a mut Pager<S>,
    seen: HashSet<u32>,
}

impl<S: Storage> RelLoader for Loader<'_, S> {
    const RESOLVE: bool = true;

    fn load_relation(&mut self, root: u32, columns: &[Layout], depth: u32) -> Result<Vec<Tuple>> {
        if root == 0 || !self.seen.insert(root) {
            return Err(cycle(root));
        }
        let mut payloads = Vec::new();
        btree::visit_records(self.pager, root, |_key, payload| {
            payloads.push(payload.to_vec());
            Ok(true)
        })?;
        let mut tuples = Vec::with_capacity(payloads.len());
        for payload in &payloads {
            tuples.push(codec::decode_tuple_at(payload, columns, depth, self)?);
        }
        self.seen.remove(&root);
        Ok(tuples)
    }
}

fn is_too_large(err: &Error) -> bool {
    matches!(err.kind, ErrorKind::TupleTooLarge { .. })
}

fn too_large(bytes: usize) -> Error {
    Error::new(
        ErrorKind::TupleTooLarge { bytes },
        format!("tuple is {bytes} bytes; the maximum is {MAX_TUPLE_BYTES}"),
    )
}

fn cycle(root: u32) -> Error {
    Error::new(
        ErrorKind::Corruption {
            page_id: Some(root),
        },
        "relation reference cycles",
    )
}
