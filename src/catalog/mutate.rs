//! Point maintenance for one user base relation.
//!
//! A unique secondary index key is the index attributes alone. A non-unique secondary
//! key is those attributes followed by the clustered key, so the same clustered key
//! replaces one entry. The secondary payload is the clustered key bytes. Cardinality
//! stays on the root page; `sys.Relations` has no `tuple_count` column.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{ConstraintKind, Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_CATALOG_OBJECTS, MAX_KEY_ATTRIBUTES};
use crate::storage::btree::{self, scan_prefix};
use crate::storage::codec::{Layout, encode_tuple_key, fits};
use crate::storage::hash;
use crate::storage::pager::Pager;
use crate::storage::spill::{
    decode_stored_tuple, encode_stored_tuple, release_clustered, release_payload,
};
use crate::storage::vfs::Storage;
use crate::value::{Heading, Ident, Tuple, Value};

use super::bootstrap::{catalog_replace_row, catalog_rows, catalog_write};
use super::layout::layout_of;

const KIND_BASE: &str = "base";
const KEY_NAME: &str = "key_0";

/// One secondary index declared with a new base relation.
pub(crate) struct IndexSpec<'a> {
    pub name: &'a str,
    pub attrs: &'a [&'a str],
    pub unique: bool,
}

struct Attr {
    name: String,
    type_name: String,
    layout: Layout,
}

struct Key {
    name: String,
    clustered: bool,
    attrs: Vec<String>,
}

struct Index {
    name: String,
    index_id: i64,
    root: u32,
    unique: bool,
    clustered: bool,
    distinct: bool,
    sort: bool,
    attrs: Vec<String>,
}

struct AttrDecl {
    name: String,
    type_name: String,
}

struct PlannedIndex {
    unique: bool,
    name: String,
    attrs: Vec<String>,
}

struct Shape {
    attrs: Vec<AttrDecl>,
    key: Vec<String>,
    indexes: Vec<PlannedIndex>,
}

struct Relation {
    name: String,
    rel_id: i64,
    kind: String,
    root: u32,
    attrs: Vec<Attr>,
    keys: Vec<Key>,
    indexes: Vec<Index>,
}

/// Allocate the clustered tree and one tree per secondary index, then write the catalog rows.
///
/// The caller commits. A crash before that commit drops the relation.
pub(crate) fn create_base<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    attrs: &[(&str, &str)],
    key: &[&str],
    indexes: &[IndexSpec<'_>],
) -> Result<()> {
    let name = Ident::new(name)?.as_str().to_owned();
    let shape = checked_shape(pager, &name, attrs, key, indexes)?;
    reject_existing(pager, &name, &shape.indexes)?;
    let index_count = u32::try_from(shape.indexes.len() + 1).map_err(|_| internal("catalog id"))?;
    let (rel_id, index_ids) = reserve_ids(pager, index_count)?;

    let root = btree::create(pager)?;
    let mut roots = Vec::with_capacity(shape.indexes.len());
    for _ in &shape.indexes {
        roots.push(btree::create(pager)?);
    }

    let mut rows = Vec::new();
    for (ordinal, attr) in shape.attrs.iter().enumerate() {
        let ordinal = i64::try_from(ordinal).map_err(|_| internal("catalog ordinal"))?;
        rows.push((
            "sys.Attributes",
            vec![
                text(&name),
                text(&attr.name),
                text(&attr.type_name),
                int(ordinal),
            ],
        ));
    }
    rows.push((
        "sys.Keys",
        vec![text(&name), text(KEY_NAME), Value::Bool(true), int(0)],
    ));
    let clustered_index = format!("{name}_key_0");
    for (position, attr) in shape.key.iter().enumerate() {
        let position = i64::try_from(position).map_err(|_| internal("catalog ordinal"))?;
        rows.push((
            "sys.KeyAttrs",
            vec![text(&name), text(KEY_NAME), int(position), text(attr)],
        ));
        rows.push((
            "sys.IndexAttrs",
            vec![text(&clustered_index), int(position), text(attr)],
        ));
    }
    for index in &shape.indexes {
        for (position, attr) in index.attrs.iter().enumerate() {
            let position = i64::try_from(position).map_err(|_| internal("catalog ordinal"))?;
            rows.push((
                "sys.IndexAttrs",
                vec![text(&index.name), int(position), text(attr)],
            ));
        }
    }
    let root_page = i64::from(root);
    rows.push((
        "sys.Relations",
        vec![text(&name), int(rel_id), text(KIND_BASE), int(root_page)],
    ));
    rows.push((
        "sys.Indexes",
        vec![
            text(&clustered_index),
            int(index_ids[0]),
            text(&name),
            int(root_page),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
        ],
    ));
    for (offset, index) in shape.indexes.iter().enumerate() {
        rows.push((
            "sys.Indexes",
            vec![
                text(&index.name),
                int(index_ids[offset + 1]),
                text(&name),
                int(i64::from(roots[offset])),
                Value::Bool(index.unique),
                Value::Bool(false),
                Value::Bool(false),
            ],
        ));
    }
    catalog_write(pager, rows)?;
    bump_schema(pager, 1, index_count)
}

/// Fill one secondary index from the tuples already stored.
///
/// `INDEX` creates an empty tree. Without this pass a later restrict would
/// miss every row that was inserted before the index existed.
pub(crate) fn backfill_index<S: Storage>(pager: &mut Pager<S>, index_name: &str) -> Result<()> {
    let rel_name = relation_of_index(pager, index_name)?;
    let tuples = scan_rel(pager, &rel_name)?;
    let mut rel = load_relation(pager, &rel_name)?;
    let (attrs, unique, distinct) = {
        let index = rel
            .indexes
            .iter()
            .find(|index| index.name == index_name)
            .ok_or_else(|| internal("catalog index"))?;
        if index.clustered {
            return Err(internal("catalog index"));
        }
        (index.attrs.clone(), index.unique, index.distinct)
    };
    for tuple in &tuples {
        let slots = tuple.values();
        if distinct {
            let key = encode_tuple_key(&values_named(&rel, &attrs, slots)?)?;
            let root = index_root(&rel, index_name)?;
            hash::insert(pager, root, &key)?;
        } else {
            let key = encode_tuple_key(&secondary_key(&rel, &attrs, unique, slots)?)?;
            let clustered = encode_tuple_key(&clustered_values(&rel, slots)?)?;
            let root = index_root(&rel, index_name)?;
            let new_root = btree::insert_unique(pager, root, &key, &clustered)?;
            persist_root(pager, &mut rel, index_name, new_root)?;
        }
    }
    Ok(())
}

/// Insert one tuple and maintain every secondary index. A duplicate key writes nothing.
pub(crate) fn insert_tuple<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    tuple: &Tuple,
) -> Result<()> {
    let mut rel = load_relation(pager, name)?;
    require_base(&rel)?;
    insert_new(pager, &mut rel, tuple)
}

/// Delete the tuple with this clustered key. A missing key is [`ErrorKind::Constraint`].
pub(crate) fn delete_key<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    key: &[Value],
) -> Result<()> {
    let mut rel = load_relation(pager, name)?;
    require_base(&rel)?;
    let tuple = require_tuple(pager, &rel, key)?;
    delete_existing(pager, &mut rel, &tuple)
}

/// Build a fresh tree for `tuples`, swap it in, and freelist the old one.
///
/// Uniqueness is `insert_unique` on the new tree. A duplicate key leaves the
/// old tree in place. `Ok` is the old cardinality plus the new one.
pub(crate) fn replace_relation<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    tuples: &[Tuple],
) -> Result<u64> {
    let mut rel = load_relation(pager, name)?;
    require_base(&rel)?;
    for tuple in tuples {
        check_tuple(&rel, tuple)?;
    }
    let old_count = btree::tuple_count(pager, rel.root)?;
    let clustered_name = clustered_index_name(&rel)?.to_owned();
    let mut clustered_root = btree::create(pager)?;
    let mut secondaries = Vec::new();
    for (index_name, attrs, unique, distinct) in secondary_specs(&rel) {
        let root = if distinct {
            hash::create(pager)?
        } else {
            btree::create(pager)?
        };
        secondaries.push((index_name, root, attrs, unique, distinct));
    }
    let old_clustered = rel.root;
    let mut old_secondaries = Vec::with_capacity(secondaries.len());
    for (index_name, _, _, _, _) in &secondaries {
        old_secondaries.push(index_root(&rel, index_name)?);
    }
    for tuple in tuples {
        let slots = tuple.values();
        let clustered = encode_tuple_key(&clustered_values(&rel, slots)?)?;
        let payload = encode_stored_tuple(pager, tuple)?;
        clustered_root = btree::insert_unique(pager, clustered_root, &clustered, &payload)?;
        for (_index_name, root, attrs, unique, distinct) in &mut secondaries {
            if *distinct {
                let key = encode_tuple_key(&values_named(&rel, attrs, slots)?)?;
                hash::insert(pager, *root, &key)?;
            } else {
                let key = encode_tuple_key(&secondary_key(&rel, attrs, *unique, slots)?)?;
                *root = btree::insert_unique(pager, *root, &key, &clustered)?;
            }
        }
    }
    persist_root(pager, &mut rel, &clustered_name, clustered_root)?;
    for (index_name, root, _, _, _) in &secondaries {
        persist_root(pager, &mut rel, index_name, *root)?;
    }
    release_clustered(pager, old_clustered, &layouts(&rel))?;
    btree::destroy(pager, old_clustered)?;
    for root in old_secondaries {
        btree::destroy(pager, root)?;
    }
    let new_count = u64::try_from(tuples.len()).map_err(|_| internal("tuple count"))?;
    old_count
        .checked_add(new_count)
        .ok_or_else(|| internal("tuple count"))
}

/// Replace the tuple identified by `old_key`. Roots are reloaded between the delete and the insert.
pub(crate) fn update_tuple<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    old_key: &[Value],
    tuple: &Tuple,
) -> Result<()> {
    let mut rel = load_relation(pager, name)?;
    require_base(&rel)?;
    let old = require_tuple(pager, &rel, old_key)?;
    check_tuple(&rel, tuple)?;
    reject_conflicts(pager, &rel, tuple, Some(&old))?;
    delete_existing(pager, &mut rel, &old)?;
    let mut rel = load_relation(pager, name)?;
    insert_new(pager, &mut rel, tuple)
}

/// The tuple for this clustered key, or `None` when it is absent.
pub(crate) fn get_key<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    key: &[Value],
) -> Result<Option<Tuple>> {
    let rel = load_relation(pager, name)?;
    lookup(pager, &rel, key)
}

/// Every tuple of `name`, in clustered key order.
pub(crate) fn scan_rel<S: Storage>(pager: &mut Pager<S>, name: &str) -> Result<Vec<Tuple>> {
    let rel = load_relation(pager, name)?;
    let columns = layouts(&rel);
    let mut rows = Vec::new();
    for (_key, payload) in btree::scan(pager, rel.root)? {
        rows.push(decode_stored_tuple(pager, &payload, &columns)?);
    }
    Ok(rows)
}

/// Tuples whose index key starts with `prefix`.
///
/// `prefix` is a non-empty leading run of the index attributes. A clustered index
/// returns the leaf payload. A secondary index fetches that payload by the clustered key.
pub(crate) fn probe_index<S: Storage>(
    pager: &mut Pager<S>,
    index_name: &str,
    prefix: &[Value],
) -> Result<Vec<Tuple>> {
    let rel_name = relation_of_index(pager, index_name)?;
    let rel = load_relation(pager, &rel_name)?;
    let (clustered_index, distinct, index_root, attr_names) = {
        let index = rel
            .indexes
            .iter()
            .find(|index| index.name == index_name)
            .ok_or_else(|| internal("catalog index"))?;
        (
            index.clustered,
            index.distinct,
            index.root,
            index.attrs.clone(),
        )
    };
    if distinct {
        return Err(Error::type_error(format!(
            "index `{index_name}` is distinct"
        )));
    }
    if prefix.is_empty() || prefix.len() > attr_names.len() {
        return Err(Error::type_error(
            "index probe needs a non-empty prefix of the index attributes",
        ));
    }
    for (name, value) in attr_names.iter().zip(prefix) {
        let attr = attr_named(&rel, name)?;
        expect_type(&attr.type_name, &attr.layout, value)?;
    }
    let encoded = encode_tuple_key(prefix)?;
    let columns = layouts(&rel);
    if clustered_index {
        let mut rows = Vec::new();
        for (_key, payload) in scan_prefix(pager, rel.root, &encoded)? {
            rows.push(decode_stored_tuple(pager, &payload, &columns)?);
        }
        return Ok(rows);
    }
    let mut rows = Vec::new();
    for (_key, clustered) in scan_prefix(pager, index_root, &encoded)? {
        let Some(payload) = btree::get(pager, rel.root, &clustered)? else {
            return Err(corrupt("index entry has no clustered tuple"));
        };
        rows.push(decode_stored_tuple(pager, &payload, &columns)?);
    }
    Ok(rows)
}

fn insert_new<S: Storage>(pager: &mut Pager<S>, rel: &mut Relation, tuple: &Tuple) -> Result<()> {
    check_tuple(rel, tuple)?;
    reject_conflicts(pager, rel, tuple, None)?;
    let slots = tuple.values();
    let clustered = encode_tuple_key(&clustered_values(rel, slots)?)?;
    let payload = encode_stored_tuple(pager, tuple)?;
    let clustered_name = clustered_index_name(rel)?.to_owned();
    let root = btree::insert_unique(pager, rel.root, &clustered, &payload)?;
    persist_root(pager, rel, &clustered_name, root)?;
    let specs = secondary_specs(rel);
    for (name, attrs, unique, distinct) in specs {
        let root = index_root(rel, &name)?;
        if distinct {
            let key = encode_tuple_key(&values_named(rel, &attrs, slots)?)?;
            hash::insert(pager, root, &key)?;
        } else {
            let key = encode_tuple_key(&secondary_key(rel, &attrs, unique, slots)?)?;
            let new_root = btree::insert_unique(pager, root, &key, &clustered)?;
            persist_root(pager, rel, &name, new_root)?;
        }
    }
    Ok(())
}

fn delete_existing<S: Storage>(
    pager: &mut Pager<S>,
    rel: &mut Relation,
    tuple: &Tuple,
) -> Result<()> {
    let slots = tuple.values();
    let clustered = encode_tuple_key(&clustered_values(rel, slots)?)?;
    let columns = layouts(rel);
    let stored = btree::get(pager, rel.root, &clustered)?;
    let specs = secondary_specs(rel);
    let mut secondaries = Vec::with_capacity(specs.len());
    for (name, attrs, unique, distinct) in specs {
        let values = if distinct {
            values_named(rel, &attrs, slots)?
        } else {
            secondary_key(rel, &attrs, unique, slots)?
        };
        secondaries.push((name, encode_tuple_key(&values)?, distinct));
    }
    for (name, key, distinct) in secondaries {
        let root = index_root(rel, &name)?;
        if distinct {
            hash::remove(pager, root, &key)?;
        } else {
            let new_root = btree::remove(pager, root, &key)?;
            persist_root(pager, rel, &name, new_root)?;
        }
    }
    let clustered_name = clustered_index_name(rel)?.to_owned();
    let root = btree::remove(pager, rel.root, &clustered)?;
    persist_root(pager, rel, &clustered_name, root)?;
    if let Some(stored) = stored {
        release_payload(pager, &stored, &columns)?;
    }
    Ok(())
}

fn persist_root<S: Storage>(
    pager: &mut Pager<S>,
    rel: &mut Relation,
    index_name: &str,
    new_root: u32,
) -> Result<()> {
    if new_root == 0 {
        return Err(internal("catalog root"));
    }
    let (index_id, unique, clustered, sort, old) = {
        let index = rel
            .indexes
            .iter()
            .find(|index| index.name == index_name)
            .ok_or_else(|| internal("catalog index"))?;
        let old = if index.clustered {
            rel.root
        } else {
            index.root
        };
        (
            index.index_id,
            index.unique,
            index.clustered,
            index.sort,
            old,
        )
    };
    if old == new_root {
        return Ok(());
    }
    let rel_name = rel.name.clone();
    let rel_id = rel.rel_id;
    let kind = rel.kind.clone();
    if clustered {
        rel.root = new_root;
    }
    if let Some(index) = rel
        .indexes
        .iter_mut()
        .find(|index| index.name == index_name)
    {
        index.root = new_root;
    }
    let root_page = i64::from(new_root);
    if clustered {
        catalog_replace_row(
            pager,
            "sys.Relations",
            vec![text(&rel_name), int(rel_id), text(&kind), int(root_page)],
        )?;
    }
    catalog_replace_row(
        pager,
        "sys.Indexes",
        vec![
            text(index_name),
            int(index_id),
            text(&rel_name),
            int(root_page),
            Value::Bool(unique),
            Value::Bool(clustered),
            Value::Bool(sort),
        ],
    )
}

fn reject_conflicts<S: Storage>(
    pager: &mut Pager<S>,
    rel: &Relation,
    tuple: &Tuple,
    old: Option<&Tuple>,
) -> Result<()> {
    let new_key = clustered_values(rel, tuple.values())?;
    let old_key = match old {
        Some(old) => Some(clustered_values(rel, old.values())?),
        None => None,
    };
    if old_key.as_ref() != Some(&new_key)
        && btree::get(pager, rel.root, &encode_tuple_key(&new_key)?)?.is_some()
    {
        return Err(duplicate_key(KEY_NAME));
    }
    let old_bytes = match &old_key {
        Some(values) => Some(encode_tuple_key(values)?),
        None => None,
    };
    let unique_indexes: Vec<(String, Vec<String>)> = rel
        .indexes
        .iter()
        .filter(|index| !index.clustered && index.unique)
        .map(|index| (index.name.clone(), index.attrs.clone()))
        .collect();
    for (name, attrs) in unique_indexes {
        let encoded = encode_tuple_key(&values_named(rel, &attrs, tuple.values())?)?;
        let root = index_root(rel, &name)?;
        if let Some(payload) = btree::get(pager, root, &encoded)? {
            let own = old_bytes.as_ref().is_some_and(|bytes| bytes == &payload);
            if !own {
                return Err(duplicate_key(&name));
            }
        }
    }
    Ok(())
}

fn lookup<S: Storage>(
    pager: &mut Pager<S>,
    rel: &Relation,
    key: &[Value],
) -> Result<Option<Tuple>> {
    check_key(rel, key)?;
    let encoded = encode_tuple_key(key)?;
    let Some(payload) = btree::get(pager, rel.root, &encoded)? else {
        return Ok(None);
    };
    Ok(Some(decode_stored_tuple(pager, &payload, &layouts(rel))?))
}

/// Free nested relation trees of a base relation. The relation's own trees stay.
pub(crate) fn release_base_refs<S: Storage>(pager: &mut Pager<S>, name: &str) -> Result<()> {
    let rel = load_relation(pager, name)?;
    release_clustered(pager, rel.root, &layouts(&rel))
}

fn require_tuple<S: Storage>(pager: &mut Pager<S>, rel: &Relation, key: &[Value]) -> Result<Tuple> {
    lookup(pager, rel, key)?.ok_or_else(missing_key)
}

fn check_tuple(rel: &Relation, tuple: &Tuple) -> Result<()> {
    if tuple.len() != rel.attrs.len() {
        return Err(Error::type_error(format!(
            "tuple has {} values; `{}` has {}",
            tuple.len(),
            rel.name,
            rel.attrs.len()
        )));
    }
    for (attr, value) in rel.attrs.iter().zip(tuple.values()) {
        expect_type(&attr.type_name, &attr.layout, value)?;
    }
    Ok(())
}

fn check_key(rel: &Relation, key: &[Value]) -> Result<()> {
    let clustered = clustered_key(rel)?;
    if key.len() != clustered.attrs.len() {
        return Err(Error::type_error(format!(
            "key has {} values; `{}` has {}",
            key.len(),
            clustered.name,
            clustered.attrs.len()
        )));
    }
    for (name, value) in clustered.attrs.iter().zip(key) {
        let attr = attr_named(rel, name)?;
        expect_type(&attr.type_name, &attr.layout, value)?;
    }
    Ok(())
}

fn expect_type(ty: &str, layout: &Layout, value: &Value) -> Result<()> {
    if fits(layout, value) {
        Ok(())
    } else {
        Err(Error::type_error(format!(
            "value does not match type `{ty}`"
        )))
    }
}

fn require_base(rel: &Relation) -> Result<()> {
    if rel.kind == KIND_BASE {
        Ok(())
    } else {
        Err(Error::type_error(format!(
            "relation `{}` is not a base relation",
            rel.name
        )))
    }
}

fn checked_shape<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    attrs: &[(&str, &str)],
    key: &[&str],
    indexes: &[IndexSpec<'_>],
) -> Result<Shape> {
    if attrs.is_empty() {
        return Err(Error::type_error("a relation needs an attribute"));
    }
    let mut pairs = Vec::with_capacity(attrs.len());
    let mut declared = Vec::with_capacity(attrs.len());
    for (attr, ty) in attrs {
        let attr = Ident::new(*attr)?;
        layout_of(pager, ty)?;
        let parsed = crate::parse::parse_type_only(ty)
            .map_err(|_| Error::type_error(format!("unknown type `{ty}`")))?;
        declared.push(AttrDecl {
            name: attr.as_str().to_owned(),
            type_name: (*ty).to_owned(),
        });
        pairs.push((attr, parsed));
    }
    let heading = Heading::try_new(pairs)?;
    let key_attrs = require_known(&heading, key, true)?;
    let mut names = BTreeSet::new();
    let clustered_index = format!("{name}_key_0");
    Ident::new(clustered_index.as_str())?;
    names.insert(clustered_index);
    let mut secondaries = Vec::with_capacity(indexes.len());
    for index in indexes {
        let index_name = Ident::new(index.name)?.as_str().to_owned();
        if !names.insert(index_name.clone()) {
            return Err(Error::type_error(format!("duplicate index `{index_name}`")));
        }
        let index_attrs = require_known(&heading, index.attrs, false)?;
        secondaries.push(PlannedIndex {
            unique: index.unique,
            name: index_name,
            attrs: index_attrs,
        });
    }
    Ok(Shape {
        attrs: declared,
        key: key_attrs,
        indexes: secondaries,
    })
}

fn require_known(heading: &Heading, names: &[&str], key: bool) -> Result<Vec<String>> {
    if names.is_empty() {
        return Err(Error::type_error(if key {
            "a key needs an attribute"
        } else {
            "an index needs an attribute"
        }));
    }
    if key && names.len() > MAX_KEY_ATTRIBUTES {
        return Err(Error::type_error(format!(
            "a key has {} attributes; the maximum is {MAX_KEY_ATTRIBUTES}",
            names.len()
        )));
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let ident = Ident::new(*name)?;
        if heading.get(&ident).is_none() {
            return Err(Error::type_error(format!("unknown attribute `{ident}`")));
        }
        if !seen.insert(ident.as_str().to_owned()) {
            return Err(Error::type_error(format!("duplicate attribute `{ident}`")));
        }
        out.push(ident.as_str().to_owned());
    }
    Ok(out)
}

fn reject_existing<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    indexes: &[PlannedIndex],
) -> Result<()> {
    for row in catalog_rows(pager, "sys.Relations")? {
        if text_field(&row, 0)? == name {
            return Err(Error::type_error(format!(
                "relation `{name}` already exists"
            )));
        }
    }
    let mut wanted = BTreeSet::new();
    wanted.insert(format!("{name}_key_0"));
    for index in indexes {
        wanted.insert(index.name.clone());
    }
    for row in catalog_rows(pager, "sys.Indexes")? {
        let existing = text_field(&row, 0)?;
        if wanted.contains(&existing) {
            return Err(Error::type_error(format!(
                "index `{existing}` already exists"
            )));
        }
    }
    Ok(())
}

fn reserve_ids<S: Storage>(pager: &mut Pager<S>, index_count: u32) -> Result<(i64, Vec<i64>)> {
    let header = pager.header()?;
    let ceiling = 14u32
        .checked_add(MAX_CATALOG_OBJECTS)
        .ok_or_else(|| internal("catalog id"))?;
    if !id_range_fits(header.next_rel_id, 1, ceiling)
        || !id_range_fits(header.next_index_id, index_count, ceiling)
    {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::Relations),
            "catalog object cap",
        ));
    }
    let rel_id = i64::from(header.next_rel_id);
    let mut next = header.next_index_id;
    let mut index_ids =
        Vec::with_capacity(usize::try_from(index_count).map_err(|_| internal("catalog id"))?);
    for _ in 0..index_count {
        index_ids.push(i64::from(next));
        next = next.checked_add(1).ok_or_else(|| internal("catalog id"))?;
    }
    Ok((rel_id, index_ids))
}

fn id_range_fits(next: u32, count: u32, ceiling: u32) -> bool {
    let Some(last) = count
        .checked_sub(1)
        .and_then(|extra| next.checked_add(extra))
    else {
        return false;
    };
    count > 0 && last <= ceiling
}

fn bump_schema<S: Storage>(pager: &mut Pager<S>, rels: u32, indexes: u32) -> Result<()> {
    let mut header = pager.header()?;
    header.next_rel_id = header
        .next_rel_id
        .checked_add(rels)
        .ok_or_else(|| internal("catalog id"))?;
    header.next_index_id = header
        .next_index_id
        .checked_add(indexes)
        .ok_or_else(|| internal("catalog id"))?;
    header.schema_version = header
        .schema_version
        .checked_add(1)
        .ok_or_else(|| internal("catalog id"))?;
    pager.write_page(0, header.encode()?)
}

fn load_relation<S: Storage>(pager: &mut Pager<S>, name: &str) -> Result<Relation> {
    let mut found = None;
    for row in catalog_rows(pager, "sys.Relations")? {
        if text_field(&row, 0)? == name {
            found = Some(row);
            break;
        }
    }
    let row = found.ok_or_else(|| Error::type_error(format!("unknown relation `{name}`")))?;
    let rel_id = int_field(&row, 1)?;
    let kind = text_field(&row, 2)?;
    if kind == "view" {
        let root = u32::try_from(int_field(&row, 3)?).map_err(|_| corrupt("catalog root"))?;
        return Ok(Relation {
            name: name.to_owned(),
            rel_id,
            kind,
            root,
            attrs: Vec::new(),
            keys: Vec::new(),
            indexes: Vec::new(),
        });
    }
    let root = root_field(&row, 3)?;

    let mut attr_parts = Vec::new();
    for row in catalog_rows(pager, "sys.Attributes")? {
        if text_field(&row, 0)? != name {
            continue;
        }
        let ordinal =
            usize::try_from(int_field(&row, 3)?).map_err(|_| corrupt("catalog attribute"))?;
        let type_name = text_field(&row, 2)?;
        attr_parts.push((
            ordinal,
            Attr {
                name: text_field(&row, 1)?,
                layout: layout_of(pager, &type_name).map_err(|_| corrupt("catalog type"))?,
                type_name,
            },
        ));
    }
    let attrs = by_position(attr_parts, "catalog attribute")?;
    if attrs.is_empty() {
        return Err(corrupt("catalog attribute"));
    }

    let mut keys = Vec::new();
    for row in catalog_rows(pager, "sys.Keys")? {
        if text_field(&row, 0)? != name {
            continue;
        }
        let key_name = text_field(&row, 1)?;
        if keys.iter().any(|key: &Key| key.name == key_name) {
            return Err(corrupt("catalog key"));
        }
        keys.push(Key {
            name: key_name,
            clustered: bool_field(&row, 2)?,
            attrs: Vec::new(),
        });
    }
    let mut key_parts: Vec<(String, usize, String)> = Vec::new();
    for row in catalog_rows(pager, "sys.KeyAttrs")? {
        if text_field(&row, 0)? != name {
            continue;
        }
        key_parts.push((
            text_field(&row, 1)?,
            usize::try_from(int_field(&row, 2)?).map_err(|_| corrupt("catalog key"))?,
            text_field(&row, 3)?,
        ));
    }
    for key in &mut keys {
        let parts = key_parts
            .iter()
            .filter(|(key_name, _, _)| key_name == &key.name)
            .map(|(_, position, attr)| (*position, attr.clone()))
            .collect();
        key.attrs = by_position(parts, "catalog key")?;
        if key.attrs.is_empty() {
            return Err(corrupt("catalog key"));
        }
    }
    if keys.iter().filter(|key| key.clustered).count() != 1 {
        return Err(corrupt("catalog key"));
    }

    let mut indexes = Vec::new();
    for row in catalog_rows(pager, "sys.Indexes")? {
        if text_field(&row, 2)? != name {
            continue;
        }
        let index_name = text_field(&row, 0)?;
        if indexes.iter().any(|index: &Index| index.name == index_name) {
            return Err(corrupt("catalog index"));
        }
        let root = root_field(&row, 3)?;
        let clustered = bool_field(&row, 5)?;
        let distinct = !clustered && hash::is_distinct(pager, root)?;
        indexes.push(Index {
            name: index_name,
            index_id: int_field(&row, 1)?,
            root,
            unique: bool_field(&row, 4)?,
            clustered,
            distinct,
            sort: bool_field(&row, 6)?,
            attrs: Vec::new(),
        });
    }
    let index_rows = catalog_rows(pager, "sys.IndexAttrs")?;
    for index in &mut indexes {
        let mut parts = Vec::new();
        for row in &index_rows {
            if text_field(row, 0)? != index.name {
                continue;
            }
            parts.push((
                usize::try_from(int_field(row, 1)?).map_err(|_| corrupt("catalog index"))?,
                text_field(row, 2)?,
            ));
        }
        index.attrs = by_position(parts, "catalog index")?;
        if index.attrs.is_empty() {
            return Err(corrupt("catalog index"));
        }
    }
    if indexes.iter().filter(|index| index.clustered).count() != 1 {
        return Err(corrupt("catalog index"));
    }
    let clustered_root = indexes
        .iter()
        .find(|index| index.clustered)
        .map(|index| index.root);
    if clustered_root != Some(root) {
        return Err(corrupt("catalog root"));
    }
    Ok(Relation {
        name: name.to_owned(),
        rel_id,
        kind,
        root,
        attrs,
        keys,
        indexes,
    })
}

fn relation_of_index<S: Storage>(pager: &mut Pager<S>, index_name: &str) -> Result<String> {
    for row in catalog_rows(pager, "sys.Indexes")? {
        if text_field(&row, 0)? == index_name {
            return text_field(&row, 2);
        }
    }
    Err(Error::type_error(format!("unknown index `{index_name}`")))
}

fn by_position<T>(mut parts: Vec<(usize, T)>, label: &'static str) -> Result<Vec<T>> {
    parts.sort_by_key(|(position, _)| *position);
    let mut out = Vec::with_capacity(parts.len());
    for (expected, (position, item)) in parts.into_iter().enumerate() {
        if position != expected {
            return Err(corrupt(label));
        }
        out.push(item);
    }
    Ok(out)
}

fn clustered_key(rel: &Relation) -> Result<&Key> {
    rel.keys
        .iter()
        .find(|key| key.clustered)
        .ok_or_else(|| internal("catalog key"))
}

fn clustered_index_name(rel: &Relation) -> Result<&str> {
    rel.indexes
        .iter()
        .find(|index| index.clustered)
        .map(|index| index.name.as_str())
        .ok_or_else(|| internal("catalog index"))
}

fn index_root(rel: &Relation, name: &str) -> Result<u32> {
    rel.indexes
        .iter()
        .find(|index| index.name == name)
        .map(|index| index.root)
        .ok_or_else(|| internal("catalog index"))
}

fn clustered_values(rel: &Relation, tuple: &[Value]) -> Result<Vec<Value>> {
    let key = clustered_key(rel)?;
    values_named(rel, &key.attrs, tuple)
}

fn secondary_specs(rel: &Relation) -> Vec<(String, Vec<String>, bool, bool)> {
    rel.indexes
        .iter()
        .filter(|index| !index.clustered)
        .map(|index| {
            (
                index.name.clone(),
                index.attrs.clone(),
                index.unique,
                index.distinct,
            )
        })
        .collect()
}

fn secondary_key(
    rel: &Relation,
    attrs: &[String],
    unique: bool,
    tuple: &[Value],
) -> Result<Vec<Value>> {
    let mut values = values_named(rel, attrs, tuple)?;
    if !unique {
        values.extend(clustered_values(rel, tuple)?);
    }
    Ok(values)
}

/// `None` when `name` is not a distinct index, or the counts match the base relation.
pub(crate) fn distinct_mismatch<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
) -> Result<Option<String>> {
    let mut found = None;
    for row in catalog_rows(pager, "sys.Indexes")? {
        if text_field(&row, 0)? == name {
            found = Some((root_field(&row, 3)?, text_field(&row, 2)?));
            break;
        }
    }
    let Some((root, rel_name)) = found else {
        return Ok(None);
    };
    if !hash::is_distinct(pager, root)? {
        return Ok(None);
    }
    let rel = load_relation(pager, &rel_name)?;
    let attrs = rel
        .indexes
        .iter()
        .find(|index| index.name == name)
        .map(|index| index.attrs.clone())
        .ok_or_else(|| internal("catalog index"))?;
    let mut expected = BTreeMap::new();
    for tuple in scan_rel(pager, &rel_name)? {
        let key = encode_tuple_key(&values_named(&rel, &attrs, tuple.values())?)?;
        let count = expected.entry(key).or_insert(0u64);
        *count = count
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorKind::Arithmetic, "distinct count overflowed"))?;
    }
    let mut actual = BTreeMap::new();
    for (key, count) in hash::groups(pager, root)? {
        actual.insert(key, count);
    }
    if actual == expected {
        Ok(None)
    } else {
        Ok(Some(format!(
            "{name}: distinct count does not match the relation"
        )))
    }
}

fn values_named(rel: &Relation, names: &[String], tuple: &[Value]) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let ordinal = attr_ordinal(rel, name)?;
        let value = tuple.get(ordinal).ok_or_else(|| corrupt("catalog tuple"))?;
        out.push(value.clone());
    }
    Ok(out)
}

fn attr_named<'a>(rel: &'a Relation, name: &str) -> Result<&'a Attr> {
    rel.attrs
        .iter()
        .find(|attr| attr.name == name)
        .ok_or_else(|| corrupt("catalog attribute"))
}

fn attr_ordinal(rel: &Relation, name: &str) -> Result<usize> {
    rel.attrs
        .iter()
        .position(|attr| attr.name == name)
        .ok_or_else(|| corrupt("catalog attribute"))
}

fn layouts(rel: &Relation) -> Vec<Layout> {
    rel.attrs.iter().map(|attr| attr.layout.clone()).collect()
}

fn text_field(tuple: &Tuple, index: usize) -> Result<String> {
    match field(tuple, index)? {
        Value::Text(value) => Ok(value.clone()),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn int_field(tuple: &Tuple, index: usize) -> Result<i64> {
    match field(tuple, index)? {
        Value::Int(value) => Ok(*value),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn bool_field(tuple: &Tuple, index: usize) -> Result<bool> {
    match field(tuple, index)? {
        Value::Bool(value) => Ok(*value),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn root_field(tuple: &Tuple, index: usize) -> Result<u32> {
    let id = int_field(tuple, index)?;
    let root = u32::try_from(id).map_err(|_| corrupt("catalog root"))?;
    if root == 0 {
        Err(corrupt("catalog root"))
    } else {
        Ok(root)
    }
}

fn field(tuple: &Tuple, index: usize) -> Result<&Value> {
    tuple
        .values()
        .get(index)
        .ok_or_else(|| corrupt("catalog tuple"))
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn int(value: i64) -> Value {
    Value::Int(value)
}

fn duplicate_key(name: &str) -> Error {
    Error::new(
        ErrorKind::Constraint {
            name: name.to_owned(),
            kind: ConstraintKind::Key,
        },
        format!("duplicate key {name}"),
    )
}

fn missing_key() -> Error {
    Error::new(
        ErrorKind::Constraint {
            name: "key".to_owned(),
            kind: ConstraintKind::Key,
        },
        "key is not in the tree",
    )
}

fn corrupt(message: &'static str) -> Error {
    Error::new(ErrorKind::Corruption { page_id: None }, message)
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

#[cfg(test)]
mod tests {
    use super::{
        IndexSpec, create_base, delete_key, get_key, insert_tuple, probe_index, scan_rel,
        update_tuple,
    };
    use crate::catalog::bootstrap::{bootstrap, catalog_rows};
    use crate::error::{ConstraintKind, ErrorKind};
    use crate::storage::btree;
    use crate::storage::pager::{Pager, PagerOptions};
    use crate::storage::vfs::SimDisk;
    use crate::value::{Tuple, Value};
    use std::collections::BTreeSet;

    fn fresh() -> Pager<SimDisk> {
        let mut pager = Pager::create(SimDisk::new(), PagerOptions::default()).expect("create");
        bootstrap(&mut pager).expect("bootstrap");
        pager
    }

    fn crash_open(pager: Pager<SimDisk>) -> Pager<SimDisk> {
        let mut disk = pager.into_storage();
        disk.crash();
        Pager::open(disk, PagerOptions::default()).expect("recover")
    }

    fn row(id: i64, name: &str, note: &str) -> Tuple {
        Tuple::new(vec![
            Value::Int(id),
            Value::Text(name.to_owned()),
            Value::Text(note.to_owned()),
        ])
    }

    fn key_name(err_kind: &ErrorKind) -> Option<&str> {
        match err_kind {
            ErrorKind::Constraint {
                kind: ConstraintKind::Key,
                name,
            } => Some(name),
            _ => None,
        }
    }

    fn supplier<S: crate::storage::vfs::Storage>(pager: &mut Pager<S>) {
        create_base(
            pager,
            "S",
            &[("id", "Int"), ("name", "Text"), ("note", "Text")],
            &["id"],
            &[
                IndexSpec {
                    name: "S_name",
                    attrs: &["name"],
                    unique: true,
                },
                IndexSpec {
                    name: "S_note",
                    attrs: &["note"],
                    unique: false,
                },
            ],
        )
        .expect("create");
    }

    fn relation_root(pager: &mut Pager<SimDisk>, name: &str) -> u32 {
        let rows = catalog_rows(pager, "sys.Relations").expect("relations");
        let row = rows
            .iter()
            .find(|row| matches!(row.values().first(), Some(Value::Text(found)) if found == name))
            .expect("row");
        match row.values().get(3) {
            Some(Value::Int(root)) => u32::try_from(*root).expect("root"),
            _ => panic!("root"),
        }
    }

    #[test]
    fn secondary_probes_match_the_scan_and_a_crash_drops_the_open_insert() {
        let mut pager = fresh();
        supplier(&mut pager);
        pager.commit_frames().expect("commit relation");
        let header = pager.header().expect("header");
        assert_eq!(header.schema_version, 1);
        assert_eq!(header.next_rel_id, 16);
        assert_eq!(header.next_index_id, 18);
        let relations = catalog_rows(&mut pager, "sys.Relations").expect("relations");
        let stored = relations
            .iter()
            .find(|row| matches!(row.values().first(), Some(Value::Text(name)) if name == "S"))
            .expect("S");
        assert_eq!(stored.values().len(), 4);

        insert_tuple(&mut pager, "S", &row(1, "a", "n")).expect("row 1");
        insert_tuple(&mut pager, "S", &row(2, "b", "m")).expect("row 2");
        pager.commit_frames().expect("commit rows");
        assert_eq!(pager.header().expect("header").schema_version, 1);
        let committed = scan_rel(&mut pager, "S").expect("scan");
        assert_eq!(committed, vec![row(1, "a", "n"), row(2, "b", "m")]);

        let err = update_tuple(&mut pager, "S", &[Value::Int(1)], &row(1, "b", "n"))
            .expect_err("duplicate name");
        assert_eq!(key_name(&err.kind), Some("S_name"));
        assert_eq!(scan_rel(&mut pager, "S").expect("unchanged"), committed);
        let err = insert_tuple(&mut pager, "S", &row(1, "z", "z")).expect_err("duplicate id");
        assert_eq!(key_name(&err.kind), Some("key_0"));
        assert_eq!(scan_rel(&mut pager, "S").expect("unchanged"), committed);

        insert_tuple(&mut pager, "S", &row(3, "c", "n")).expect("uncommitted");
        let mut pager = crash_open(pager);
        assert_eq!(scan_rel(&mut pager, "S").expect("recovered"), committed);
        assert_eq!(
            probe_index(&mut pager, "S_name", &[Value::Text("a".to_owned())]).expect("name"),
            vec![row(1, "a", "n")]
        );
        assert_eq!(
            probe_index(&mut pager, "S_note", &[Value::Text("n".to_owned())]).expect("note"),
            vec![row(1, "a", "n")]
        );

        delete_key(&mut pager, "S", &[Value::Int(2)]).expect("delete");
        pager.commit_frames().expect("commit delete");
        assert_eq!(
            scan_rel(&mut pager, "S").expect("after delete"),
            vec![row(1, "a", "n")]
        );
        assert!(
            probe_index(&mut pager, "S_name", &[Value::Text("b".to_owned())])
                .expect("gone")
                .is_empty()
        );

        update_tuple(&mut pager, "S", &[Value::Int(1)], &row(1, "a", "z")).expect("note");
        pager.commit_frames().expect("commit note");
        assert_eq!(
            probe_index(&mut pager, "S_name", &[Value::Text("a".to_owned())]).expect("name"),
            vec![row(1, "a", "z")]
        );
        assert!(
            probe_index(&mut pager, "S_note", &[Value::Text("n".to_owned())])
                .expect("old note")
                .is_empty()
        );
        assert_eq!(
            probe_index(&mut pager, "S_note", &[Value::Text("z".to_owned())]).expect("new note"),
            vec![row(1, "a", "z")]
        );

        update_tuple(&mut pager, "S", &[Value::Int(1)], &row(1, "q", "z")).expect("rename");
        pager.commit_frames().expect("commit rename");
        assert!(
            probe_index(&mut pager, "S_name", &[Value::Text("a".to_owned())])
                .expect("old name")
                .is_empty()
        );
        assert_eq!(
            probe_index(&mut pager, "S_name", &[Value::Text("q".to_owned())]).expect("new name"),
            vec![row(1, "q", "z")]
        );

        update_tuple(&mut pager, "S", &[Value::Int(1)], &row(8, "q", "z")).expect("rekey");
        pager.commit_frames().expect("commit rekey");
        assert!(
            get_key(&mut pager, "S", &[Value::Int(1)])
                .expect("old")
                .is_none()
        );
        assert_eq!(
            get_key(&mut pager, "S", &[Value::Int(8)]).expect("new"),
            Some(row(8, "q", "z"))
        );
        assert_eq!(
            probe_index(&mut pager, "S_name", &[Value::Text("q".to_owned())]).expect("still"),
            scan_rel(&mut pager, "S").expect("scan")
        );

        let err = delete_key(&mut pager, "S", &[Value::Int(2)]).expect_err("missing");
        assert_eq!(key_name(&err.kind), Some("key"));
        let err = insert_tuple(
            &mut pager,
            "S",
            &Tuple::new(vec![
                Value::Int(9),
                Value::Bool(true),
                Value::Text("x".to_owned()),
            ]),
        )
        .expect_err("type");
        assert!(matches!(err.kind, ErrorKind::Type));
        assert_eq!(
            scan_rel(&mut pager, "S").expect("final"),
            vec![row(8, "q", "z")]
        );

        let root = relation_root(&mut pager, "S");
        btree::check(&mut pager, root).expect("check");
        let names = probe_index(&mut pager, "S_name", &[Value::Text("q".to_owned())]).expect("q");
        let notes = probe_index(&mut pager, "S_note", &[Value::Text("z".to_owned())]).expect("z");
        assert_eq!(BTreeSet::from_iter(names), BTreeSet::from_iter(notes));
    }

    #[test]
    fn a_split_records_the_new_root_and_survives_a_crash() {
        let mut pager = fresh();
        create_base(
            &mut pager,
            "S",
            &[("id", "Int"), ("name", "Text"), ("blob", "Text")],
            &["id"],
            &[IndexSpec {
                name: "S_name",
                attrs: &["name"],
                unique: true,
            }],
        )
        .expect("create");
        pager.commit_frames().expect("commit relation");
        let before = relation_root(&mut pager, "S");
        let blob = "x".repeat(1500);
        for id in 1..=3 {
            let name = format!("n{id}");
            insert_tuple(&mut pager, "S", &row(id, &name, &blob)).expect("fat");
        }
        pager.commit_frames().expect("commit rows");
        let mut pager = crash_open(pager);
        let after = relation_root(&mut pager, "S");
        assert_ne!(before, after);
        btree::check(&mut pager, after).expect("check");
        assert_eq!(scan_rel(&mut pager, "S").expect("scan").len(), 3);
        assert_eq!(
            probe_index(&mut pager, "S_name", &[Value::Text("n2".to_owned())])
                .expect("probe")
                .len(),
            1
        );
    }
}
