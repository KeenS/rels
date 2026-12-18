//! Create the system relations and commit them.
//!
//! Headings live here once. Bootstrap writes those same headings into `sys.Attributes`,
//! and later passes return them to users from here.

use crate::error::{Error, ErrorKind, Result};
use crate::limits::MAX_KEY_ATTRIBUTES;
use crate::storage::btree::{self, insert_unique, remove};
use crate::storage::codec::{Layout, decode_tuple, encode_tuple, encode_tuple_key};
use crate::storage::page::CatalogRoots;
use crate::storage::pager::Pager;
use crate::storage::vfs::Storage;
use crate::value::{Heading, Ident, Tuple, TypeRef, Value};

const NEXT_TYPE_ID: u32 = 100;
const KEY_NAME: &str = "key_0";
const KIND_SYSTEM: &str = "system";

const RELATIONS: usize = 0;
const ATTRIBUTES: usize = 1;
const SCALAR_TYPES: usize = 2;
const TYPE_CONSTRAINTS: usize = 3;
const KEYS: usize = 4;
const KEY_ATTRS: usize = 5;
const INDEXES: usize = 6;
const INDEX_ATTRS: usize = 7;
const CONSTRAINTS: usize = 8;
const VIEWS: usize = 9;
const VARIANTS: usize = 10;
const VARIANT_FIELDS: usize = 11;
const TYPE_PARAMS: usize = 12;
const TYPE_ARGS: usize = 13;
const OPERATORS: usize = 14;

const SLOTS: [usize; 15] = [
    RELATIONS,
    ATTRIBUTES,
    SCALAR_TYPES,
    TYPE_CONSTRAINTS,
    KEYS,
    KEY_ATTRS,
    INDEXES,
    INDEX_ATTRS,
    CONSTRAINTS,
    VIEWS,
    VARIANTS,
    VARIANT_FIELDS,
    TYPE_PARAMS,
    TYPE_ARGS,
    OPERATORS,
];

const SLOT_NAMES: [&str; 15] = [
    "sys.Relations",
    "sys.Attributes",
    "sys.ScalarTypes",
    "sys.TypeConstraints",
    "sys.Keys",
    "sys.KeyAttrs",
    "sys.Indexes",
    "sys.IndexAttrs",
    "sys.Constraints",
    "sys.Views",
    "sys.Variants",
    "sys.VariantFields",
    "sys.TypeParams",
    "sys.TypeArgs",
    "sys.Operators",
];

#[derive(Clone, Copy)]
struct RelSpec {
    name: &'static str,
    /// `(name, type)` in ordinal order. Key attributes are included.
    attrs: &'static [(&'static str, &'static str)],
    /// Key attribute names, in key order.
    key: &'static [&'static str],
}

const SPECS: [RelSpec; 15] = [
    RelSpec {
        name: "sys.Relations",
        attrs: &[
            ("name", "Text"),
            ("rel_id", "Int"),
            ("kind", "Text"),
            ("root_page", "Int"),
        ],
        key: &["name"],
    },
    RelSpec {
        name: "sys.Attributes",
        attrs: &[
            ("rel_name", "Text"),
            ("name", "Text"),
            ("type_name", "Text"),
            ("ordinal", "Int"),
        ],
        key: &["rel_name", "name"],
    },
    RelSpec {
        name: "sys.ScalarTypes",
        attrs: &[
            ("name", "Text"),
            ("type_id", "Int"),
            ("rep", "Text"),
            ("arity", "Int"),
            ("template", "Text"),
            ("precision", "Int"),
            ("scale", "Int"),
        ],
        key: &["name"],
    },
    RelSpec {
        name: "sys.TypeConstraints",
        attrs: &[("type_name", "Text"), ("bound", "Bytes"), ("src", "Text")],
        key: &["type_name"],
    },
    RelSpec {
        name: "sys.Keys",
        attrs: &[
            ("rel_name", "Text"),
            ("key_name", "Text"),
            ("clustered", "Bool"),
            ("position", "Int"),
        ],
        key: &["rel_name", "key_name"],
    },
    RelSpec {
        name: "sys.KeyAttrs",
        attrs: &[
            ("rel_name", "Text"),
            ("key_name", "Text"),
            ("position", "Int"),
            ("attr_name", "Text"),
        ],
        key: &["rel_name", "key_name", "position"],
    },
    RelSpec {
        name: "sys.Indexes",
        attrs: &[
            ("name", "Text"),
            ("index_id", "Int"),
            ("rel_name", "Text"),
            ("root_page", "Int"),
            ("unique", "Bool"),
            ("clustered", "Bool"),
            ("sort", "Bool"),
        ],
        key: &["name"],
    },
    RelSpec {
        name: "sys.IndexAttrs",
        attrs: &[
            ("index_name", "Text"),
            ("position", "Int"),
            ("attr_name", "Text"),
        ],
        key: &["index_name", "position"],
    },
    RelSpec {
        name: "sys.Constraints",
        attrs: &[
            ("name", "Text"),
            ("constraint_id", "Int"),
            ("bound", "Bytes"),
            ("src", "Text"),
        ],
        key: &["name"],
    },
    RelSpec {
        name: "sys.Views",
        attrs: &[("name", "Text"), ("bound", "Bytes"), ("src", "Text")],
        key: &["name"],
    },
    RelSpec {
        name: "sys.Variants",
        attrs: &[
            ("type_name", "Text"),
            ("variant_name", "Text"),
            ("ordinal", "Int"),
        ],
        key: &["type_name", "variant_name"],
    },
    RelSpec {
        name: "sys.VariantFields",
        attrs: &[
            ("type_name", "Text"),
            ("variant_name", "Text"),
            ("position", "Int"),
            ("field_name", "Text"),
            ("field_type", "Text"),
            ("field_kind", "Text"),
        ],
        key: &["type_name", "variant_name", "position"],
    },
    RelSpec {
        name: "sys.TypeParams",
        attrs: &[
            ("type_name", "Text"),
            ("position", "Int"),
            ("param_name", "Text"),
        ],
        key: &["type_name", "position"],
    },
    RelSpec {
        name: "sys.TypeArgs",
        attrs: &[
            ("type_name", "Text"),
            ("position", "Int"),
            ("arg_type", "Text"),
        ],
        key: &["type_name", "position"],
    },
    RelSpec {
        name: "sys.Operators",
        attrs: &[("name", "Text"), ("bound", "Bytes"), ("src", "Text")],
        key: &["name"],
    },
];

struct Tree {
    spec: RelSpec,
    root: u32,
    rel_id: i64,
    index_id: i64,
    index_name: String,
    /// Root page stored in this relation's own catalog row. Zero until that row is written.
    recorded_root: u32,
}

/// Heading of a system relation. This is the heading bootstrap stores.
pub(crate) fn system_heading(name: &str) -> Result<Heading> {
    let spec = SPECS
        .iter()
        .find(|spec| spec.name == name)
        .ok_or_else(|| internal("catalog relation"))?;
    heading(spec)
}

/// Allocate the system trees, write the rows that describe them, and commit.
///
/// Built-in type ids below 100 stay reserved. `Option` is type id 10, with `None`
/// and `Some { value T }`. Instantiations take ids from `next_type_id`, which this
/// leaves at 100. No `Txn` and no second commit path.
pub(crate) fn bootstrap<S: Storage>(pager: &mut Pager<S>) -> Result<CatalogRoots> {
    check_specs()?;
    let mut trees = create_trees(pager)?;
    insert_rows(pager, &mut trees, type_rows())?;
    let shape = shape_rows(&trees)?;
    insert_rows(pager, &mut trees, shape)?;
    let rows = root_rows(&mut trees)?;
    insert_rows(pager, &mut trees, rows)?;
    repair(pager, &mut trees)?;
    let roots = publish(pager, &trees)?;
    pager.commit_frames()?;
    Ok(roots)
}

fn check_specs() -> Result<()> {
    if SPECS.len() != SLOT_NAMES.len() || SPECS.len() != SLOTS.len() {
        return Err(internal("catalog relation"));
    }
    for (index, slot) in SLOTS.iter().enumerate() {
        if *slot != index {
            return Err(internal("catalog relation"));
        }
    }
    for (spec, name) in SPECS.iter().zip(SLOT_NAMES) {
        if spec.name != name {
            return Err(internal("catalog relation"));
        }
        validate(spec)?;
    }
    Ok(())
}

fn validate(spec: &RelSpec) -> Result<()> {
    let _ = heading(spec)?;
    if spec.key.is_empty() || spec.key.len() > MAX_KEY_ATTRIBUTES {
        return Err(internal("catalog key"));
    }
    for name in spec.key {
        ordinal(spec, name)?;
    }
    Ok(())
}

fn heading(spec: &RelSpec) -> Result<Heading> {
    let mut attrs = Vec::with_capacity(spec.attrs.len());
    for (name, ty) in spec.attrs {
        attrs.push((Ident::new(*name)?, TypeRef::named(Ident::new(*ty)?)));
    }
    Heading::try_new(attrs)
}

fn create_trees<S: Storage>(pager: &mut Pager<S>) -> Result<Vec<Tree>> {
    let mut trees = Vec::with_capacity(SPECS.len());
    for (index, spec) in SPECS.iter().enumerate() {
        let id = u32::try_from(index + 1).map_err(|_| internal("catalog id"))?;
        trees.push(Tree {
            spec: *spec,
            root: btree::create(pager)?,
            rel_id: i64::from(id),
            index_id: i64::from(id),
            index_name: format!("{}_key_0", spec.name),
            recorded_root: 0,
        });
    }
    Ok(trees)
}

fn type_rows() -> Vec<(usize, Vec<Value>)> {
    let mut rows = Vec::new();
    for (name, id, rep) in [
        ("Bool", 1, "bool"),
        ("Int", 2, "int"),
        ("Text", 3, "text"),
        ("Bytes", 4, "bytes"),
    ] {
        rows.push((SCALAR_TYPES, scalar_row(name, id, rep, 0)));
    }
    rows.push((SCALAR_TYPES, scalar_row("Option", 10, "union", 1)));
    rows.push((TYPE_PARAMS, vec![text("Option"), int(0), text("T")]));
    rows.push((VARIANTS, vec![text("Option"), text("None"), int(0)]));
    rows.push((VARIANTS, vec![text("Option"), text("Some"), int(1)]));
    rows.push((
        VARIANT_FIELDS,
        vec![
            text("Option"),
            text("Some"),
            int(0),
            text("value"),
            text("T"),
            text("param"),
        ],
    ));
    rows
}

fn scalar_row(name: &str, id: i64, rep: &str, arity: i64) -> Vec<Value> {
    vec![
        text(name),
        int(id),
        text(rep),
        int(arity),
        text(""),
        int(0),
        int(0),
    ]
}

fn shape_rows(trees: &[Tree]) -> Result<Vec<(usize, Vec<Value>)>> {
    let mut rows = Vec::new();
    for tree in trees {
        for (ordinal, (name, ty)) in tree.spec.attrs.iter().enumerate() {
            let ordinal = i64::try_from(ordinal).map_err(|_| internal("catalog ordinal"))?;
            rows.push((
                ATTRIBUTES,
                vec![text(tree.spec.name), text(name), text(ty), int(ordinal)],
            ));
        }
        rows.push((
            KEYS,
            vec![
                text(tree.spec.name),
                text(KEY_NAME),
                Value::Bool(true),
                int(0),
            ],
        ));
        for (position, attr) in tree.spec.key.iter().enumerate() {
            let position = i64::try_from(position).map_err(|_| internal("catalog ordinal"))?;
            rows.push((
                KEY_ATTRS,
                vec![
                    text(tree.spec.name),
                    text(KEY_NAME),
                    int(position),
                    text(attr),
                ],
            ));
            rows.push((
                INDEX_ATTRS,
                vec![text(&tree.index_name), int(position), text(attr)],
            ));
        }
    }
    Ok(rows)
}

/// Remember the root each row names, then build those rows. Later inserts may move
/// `sys.Relations` or `sys.Indexes`; [`repair`] rewrites a row whose page changed.
fn root_rows(trees: &mut [Tree]) -> Result<Vec<(usize, Vec<Value>)>> {
    let mut rows = Vec::with_capacity(trees.len() * 2);
    for tree in trees.iter_mut() {
        tree.recorded_root = tree.root;
        let root_page = i64::from(tree.root);
        rows.push((
            RELATIONS,
            vec![
                text(tree.spec.name),
                int(tree.rel_id),
                text(KIND_SYSTEM),
                int(root_page),
            ],
        ));
        rows.push((
            INDEXES,
            vec![
                text(&tree.index_name),
                int(tree.index_id),
                text(tree.spec.name),
                int(root_page),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(false),
            ],
        ));
    }
    Ok(rows)
}

fn insert_rows<S: Storage>(
    pager: &mut Pager<S>,
    trees: &mut [Tree],
    rows: Vec<(usize, Vec<Value>)>,
) -> Result<()> {
    for (index, values) in rows {
        insert(pager, trees, index, values)?;
    }
    Ok(())
}

fn insert<S: Storage>(
    pager: &mut Pager<S>,
    trees: &mut [Tree],
    index: usize,
    values: Vec<Value>,
) -> Result<()> {
    let key = key_bytes(&trees[index].spec, &values)?;
    let payload = encode_tuple(&Tuple::new(values))?;
    trees[index].root = insert_unique(pager, trees[index].root, &key, &payload)?;
    Ok(())
}

fn repair<S: Storage>(pager: &mut Pager<S>, trees: &mut [Tree]) -> Result<()> {
    for _ in 0..8 {
        let Some(index) = trees
            .iter()
            .position(|tree| tree.recorded_root != tree.root)
        else {
            return Ok(());
        };
        rewrite(pager, trees, index)?;
    }
    Err(internal("catalog root"))
}

fn rewrite<S: Storage>(pager: &mut Pager<S>, trees: &mut [Tree], index: usize) -> Result<()> {
    let root_page = i64::from(trees[index].root);
    let rel_id = trees[index].rel_id;
    let index_id = trees[index].index_id;
    let rel_name = trees[index].spec.name;
    let index_name = trees[index].index_name.clone();
    replace(
        pager,
        trees,
        RELATIONS,
        &[
            text(rel_name),
            int(rel_id),
            text(KIND_SYSTEM),
            int(root_page),
        ],
    )?;
    replace(
        pager,
        trees,
        INDEXES,
        &[
            text(&index_name),
            int(index_id),
            text(rel_name),
            int(root_page),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
        ],
    )?;
    trees[index].recorded_root = u32::try_from(root_page).map_err(|_| internal("catalog root"))?;
    Ok(())
}

fn replace<S: Storage>(
    pager: &mut Pager<S>,
    trees: &mut [Tree],
    index: usize,
    values: &[Value],
) -> Result<()> {
    let key = key_bytes(&trees[index].spec, values)?;
    let payload = encode_tuple(&Tuple::new(values.to_vec()))?;
    let removed = remove(pager, trees[index].root, &key)?;
    trees[index].root = insert_unique(pager, removed, &key, &payload)?;
    Ok(())
}

fn publish<S: Storage>(pager: &mut Pager<S>, trees: &[Tree]) -> Result<CatalogRoots> {
    let mut header = pager.header()?;
    let count = u32::try_from(trees.len()).map_err(|_| internal("catalog id"))?;
    header.next_rel_id = count.checked_add(1).ok_or_else(|| internal("catalog id"))?;
    header.next_index_id = header.next_rel_id;
    header.next_type_id = NEXT_TYPE_ID;
    header.roots = roots_of(trees)?;
    let roots = header.roots;
    pager.write_page(0, header.encode()?)?;
    Ok(roots)
}

fn roots_of(trees: &[Tree]) -> Result<CatalogRoots> {
    Ok(CatalogRoots {
        relations: root_named(trees, "sys.Relations")?,
        attributes: root_named(trees, "sys.Attributes")?,
        scalar_types: root_named(trees, "sys.ScalarTypes")?,
        type_constraints: root_named(trees, "sys.TypeConstraints")?,
        keys: root_named(trees, "sys.Keys")?,
        key_attrs: root_named(trees, "sys.KeyAttrs")?,
        indexes: root_named(trees, "sys.Indexes")?,
        index_attrs: root_named(trees, "sys.IndexAttrs")?,
        constraints: root_named(trees, "sys.Constraints")?,
        views: root_named(trees, "sys.Views")?,
        variants: root_named(trees, "sys.Variants")?,
        variant_fields: root_named(trees, "sys.VariantFields")?,
        type_params: root_named(trees, "sys.TypeParams")?,
        type_args: root_named(trees, "sys.TypeArgs")?,
        operators: root_named(trees, "sys.Operators")?,
    })
}

fn root_named(trees: &[Tree], name: &str) -> Result<u32> {
    trees
        .iter()
        .find(|tree| tree.spec.name == name)
        .map(|tree| tree.root)
        .ok_or_else(|| internal("catalog relation"))
}

fn key_bytes(spec: &RelSpec, values: &[Value]) -> Result<Vec<u8>> {
    let mut slots = Vec::with_capacity(spec.key.len());
    for name in spec.key {
        let at = ordinal(spec, name)?;
        let value = values.get(at).ok_or_else(|| internal("catalog tuple"))?;
        slots.push(value.clone());
    }
    encode_tuple_key(&slots)
}

fn ordinal(spec: &RelSpec, name: &str) -> Result<usize> {
    spec.attrs
        .iter()
        .position(|(attr, _)| *attr == name)
        .ok_or_else(|| internal("catalog attribute"))
}

pub(crate) fn value_layout(ty: &str) -> Result<Layout> {
    Ok(match ty {
        "Bool" => Layout::Bool,
        "Int" => Layout::Int,
        "Text" => Layout::Text,
        "Bytes" => Layout::Bytes,
        _ => return Err(internal("catalog type")),
    })
}

/// Tuples of one system relation, in key order.
pub(crate) fn catalog_rows<S: Storage>(pager: &mut Pager<S>, name: &str) -> Result<Vec<Tuple>> {
    let index = slot_named(name)?;
    let columns = layouts_of(&SPECS[index])?;
    let root = load_trees(pager)?[index].root;
    if root == 0 {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for (_key, payload) in btree::scan(pager, root)? {
        rows.push(decode_tuple(&payload, &columns)?);
    }
    Ok(rows)
}

/// Insert catalog rows, repair system roots that moved, and store those roots.
///
/// Counters on page 0 stay as they are. Unlike [`publish`], this does not reset
/// `next_rel_id`.
pub(crate) fn catalog_write<S: Storage>(
    pager: &mut Pager<S>,
    rows: Vec<(&str, Vec<Value>)>,
) -> Result<()> {
    let mut trees = load_trees(pager)?;
    for (name, values) in rows {
        insert(pager, &mut trees, slot_named(name)?, values)?;
    }
    repair(pager, &mut trees)?;
    store_roots(pager, &trees)
}

/// Replace one system-relation row, then store any system root that moved.
pub(crate) fn catalog_replace_row<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    values: Vec<Value>,
) -> Result<()> {
    let mut trees = load_trees(pager)?;
    replace(pager, &mut trees, slot_named(name)?, &values)?;
    repair(pager, &mut trees)?;
    store_roots(pager, &trees)
}

/// Delete one system-relation row, then store any system root that moved.
///
/// `values` is the full tuple. The key columns identify the row.
pub(crate) fn catalog_delete_row<S: Storage>(
    pager: &mut Pager<S>,
    name: &str,
    values: Vec<Value>,
) -> Result<()> {
    let mut trees = load_trees(pager)?;
    let index = slot_named(name)?;
    let key = key_bytes(&trees[index].spec, &values)?;
    trees[index].root = remove(pager, trees[index].root, &key)?;
    repair(pager, &mut trees)?;
    store_roots(pager, &trees)
}

fn load_trees<S: Storage>(pager: &mut Pager<S>) -> Result<Vec<Tree>> {
    let roots = root_list(&pager.header()?.roots);
    let mut trees = Vec::with_capacity(SPECS.len());
    for (index, spec) in SPECS.iter().enumerate() {
        let root = roots[index];
        if root == 0 && index != OPERATORS {
            return Err(Error::new(
                ErrorKind::Corruption { page_id: Some(0) },
                "system root is zero",
            ));
        }
        let id = i64::from(u32::try_from(index + 1).map_err(|_| internal("catalog id"))?);
        trees.push(Tree {
            spec: *spec,
            root,
            rel_id: id,
            index_id: id,
            index_name: format!("{}_key_0", spec.name),
            recorded_root: root,
        });
    }
    if trees[OPERATORS].root != 0 {
        adopt_operator_ids(pager, &mut trees)?;
    }
    Ok(trees)
}

/// `sys.Operators` is appended, so an old file allocates its ids from the counters.
/// A zero root means the catalog is absent and keeps the placeholder ids.
fn adopt_operator_ids<S: Storage>(pager: &mut Pager<S>, trees: &mut [Tree]) -> Result<()> {
    trees[OPERATORS].rel_id = scanned_int(pager, &trees[RELATIONS], 0, "sys.Operators", 1)?;
    trees[OPERATORS].index_id = scanned_int(pager, &trees[INDEXES], 2, "sys.Operators", 1)?;
    Ok(())
}

fn scanned_int<S: Storage>(
    pager: &mut Pager<S>,
    tree: &Tree,
    match_at: usize,
    want: &str,
    take: usize,
) -> Result<i64> {
    let columns = layouts_of(&tree.spec)?;
    for (_key, payload) in btree::scan(pager, tree.root)? {
        let tuple = decode_tuple(&payload, &columns)?;
        let values = tuple.values();
        let Some(Value::Text(text)) = values.get(match_at) else {
            return Err(internal("catalog tuple"));
        };
        if text != want {
            continue;
        }
        let Some(Value::Int(id)) = values.get(take) else {
            return Err(internal("catalog tuple"));
        };
        return Ok(*id);
    }
    Err(Error::new(
        ErrorKind::Corruption { page_id: Some(0) },
        "catalog operator",
    ))
}

fn store_roots<S: Storage>(pager: &mut Pager<S>, trees: &[Tree]) -> Result<()> {
    let mut header = pager.header()?;
    header.roots = roots_of(trees)?;
    pager.write_page(0, header.encode()?)
}

fn slot_named(name: &str) -> Result<usize> {
    SPECS
        .iter()
        .position(|spec| spec.name == name)
        .ok_or_else(|| internal("catalog relation"))
}

fn layouts_of(spec: &RelSpec) -> Result<Vec<Layout>> {
    spec.attrs.iter().map(|(_, ty)| value_layout(ty)).collect()
}

fn root_list(roots: &CatalogRoots) -> [u32; 15] {
    [
        roots.relations,
        roots.attributes,
        roots.scalar_types,
        roots.type_constraints,
        roots.keys,
        roots.key_attrs,
        roots.indexes,
        roots.index_attrs,
        roots.constraints,
        roots.views,
        roots.variants,
        roots.variant_fields,
        roots.type_params,
        roots.type_args,
        roots.operators,
    ]
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn int(value: i64) -> Value {
    Value::Int(value)
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

#[cfg(test)]
mod tests {
    use super::{SPECS, bootstrap, system_heading, value_layout};
    use crate::storage::btree;
    use crate::storage::codec::{decode_tuple, encode_tuple_key};
    use crate::storage::pager::{Pager, PagerOptions};
    use crate::storage::vfs::SimDisk;
    use crate::value::{Tuple, Value};
    use std::collections::BTreeSet;

    fn fresh() -> Pager<SimDisk> {
        Pager::create(SimDisk::new(), PagerOptions::default()).expect("create")
    }

    fn crash_open(pager: Pager<SimDisk>) -> Pager<SimDisk> {
        let mut disk = pager.into_storage();
        disk.crash();
        Pager::open(disk, PagerOptions::default()).expect("recover")
    }

    fn load(pager: &mut Pager<SimDisk>, root: u32, name: &str) -> Vec<Tuple> {
        let spec = SPECS.iter().find(|spec| spec.name == name).expect("spec");
        let columns: Vec<_> = spec
            .attrs
            .iter()
            .map(|(_, ty)| value_layout(ty).expect("layout"))
            .collect();
        btree::scan(pager, root)
            .expect("scan")
            .into_iter()
            .map(|(_, payload)| decode_tuple(&payload, &columns).expect("tuple"))
            .collect()
    }

    fn text_at(tuple: &Tuple, index: usize) -> &str {
        match tuple.values().get(index) {
            Some(Value::Text(value)) => value,
            _ => panic!("text slot {index}"),
        }
    }

    fn int_at(tuple: &Tuple, index: usize) -> i64 {
        match tuple.values().get(index) {
            Some(Value::Int(value)) => *value,
            _ => panic!("int slot {index}"),
        }
    }

    fn bool_at(tuple: &Tuple, index: usize) -> bool {
        match tuple.values().get(index) {
            Some(Value::Bool(value)) => *value,
            _ => panic!("bool slot {index}"),
        }
    }

    #[test]
    fn bootstrap_records_the_system_relations_and_the_option_template() {
        let mut pager = fresh();
        let roots = bootstrap(&mut pager).expect("bootstrap");
        let mut pager = crash_open(pager);
        let header = pager.header().expect("header");
        assert_eq!(header.roots, roots);
        assert_eq!(header.next_type_id, 100);
        assert_eq!(header.next_rel_id, 16);
        assert_eq!(header.next_index_id, 16);
        assert_eq!(header.next_constraint_id, 1);

        let slots = [
            header.roots.relations,
            header.roots.attributes,
            header.roots.scalar_types,
            header.roots.type_constraints,
            header.roots.keys,
            header.roots.key_attrs,
            header.roots.indexes,
            header.roots.index_attrs,
            header.roots.constraints,
            header.roots.views,
            header.roots.variants,
            header.roots.variant_fields,
            header.roots.type_params,
            header.roots.type_args,
            header.roots.operators,
        ];
        let mut unique = slots.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), slots.len());
        assert!(unique.iter().all(|id| *id != 0));
        for root in slots {
            btree::check(&mut pager, root).expect("check");
        }

        let relations = load(&mut pager, header.roots.relations, "sys.Relations");
        let mut by_name = BTreeSet::new();
        for tuple in &relations {
            assert_eq!(text_at(tuple, 2), "system");
            by_name.insert(text_at(tuple, 0).to_owned());
            let root = int_at(tuple, 3);
            let slot = match text_at(tuple, 0) {
                "sys.Relations" => header.roots.relations,
                "sys.Attributes" => header.roots.attributes,
                "sys.ScalarTypes" => header.roots.scalar_types,
                "sys.TypeConstraints" => header.roots.type_constraints,
                "sys.Keys" => header.roots.keys,
                "sys.KeyAttrs" => header.roots.key_attrs,
                "sys.Indexes" => header.roots.indexes,
                "sys.IndexAttrs" => header.roots.index_attrs,
                "sys.Constraints" => header.roots.constraints,
                "sys.Views" => header.roots.views,
                "sys.Variants" => header.roots.variants,
                "sys.VariantFields" => header.roots.variant_fields,
                "sys.TypeParams" => header.roots.type_params,
                "sys.TypeArgs" => header.roots.type_args,
                "sys.Operators" => header.roots.operators,
                other => panic!("unexpected relation {other}"),
            };
            assert_eq!(root, i64::from(slot));
        }
        assert_eq!(by_name.len(), 15);

        let heading = system_heading("sys.Relations").expect("heading");
        let heading_names: Vec<_> = heading
            .attrs()
            .iter()
            .map(|attr| attr.name.as_str().to_owned())
            .collect();
        assert_eq!(heading_names, ["name", "rel_id", "kind", "root_page"]);
        let mut stored = Vec::new();
        for tuple in load(&mut pager, header.roots.attributes, "sys.Attributes") {
            if text_at(&tuple, 0) == "sys.Relations" {
                stored.push((int_at(&tuple, 3), text_at(&tuple, 1).to_owned()));
            }
        }
        stored.sort_by_key(|(ordinal, _)| *ordinal);
        let stored_names: Vec<_> = stored.into_iter().map(|(_, name)| name).collect();
        assert_eq!(stored_names, heading_names);

        let types = load(&mut pager, header.roots.scalar_types, "sys.ScalarTypes");
        let option = types
            .iter()
            .find(|tuple| text_at(tuple, 0) == "Option")
            .expect("Option");
        assert_eq!(int_at(option, 1), 10);
        assert_eq!(text_at(option, 2), "union");
        assert_eq!(int_at(option, 3), 1);
        assert_eq!(text_at(option, 4), "");
        let names: BTreeSet<_> = types.iter().map(|tuple| text_at(tuple, 0)).collect();
        assert_eq!(
            names,
            BTreeSet::from(["Bool", "Bytes", "Int", "Option", "Text"])
        );

        let variants = load(&mut pager, header.roots.variants, "sys.Variants");
        assert_eq!(variants.len(), 2);
        assert!(variants.iter().any(|tuple| {
            text_at(tuple, 0) == "Option" && text_at(tuple, 1) == "None" && int_at(tuple, 2) == 0
        }));
        assert!(variants.iter().any(|tuple| {
            text_at(tuple, 0) == "Option" && text_at(tuple, 1) == "Some" && int_at(tuple, 2) == 1
        }));
        let fields = load(&mut pager, header.roots.variant_fields, "sys.VariantFields");
        assert_eq!(fields.len(), 1);
        assert_eq!(text_at(&fields[0], 0), "Option");
        assert_eq!(text_at(&fields[0], 1), "Some");
        assert_eq!(int_at(&fields[0], 2), 0);
        assert_eq!(text_at(&fields[0], 3), "value");
        assert_eq!(text_at(&fields[0], 4), "T");
        assert_eq!(text_at(&fields[0], 5), "param");

        let params = load(&mut pager, header.roots.type_params, "sys.TypeParams");
        assert_eq!(params.len(), 1);
        assert_eq!(text_at(&params[0], 0), "Option");
        assert_eq!(int_at(&params[0], 1), 0);
        assert_eq!(text_at(&params[0], 2), "T");
        assert!(load(&mut pager, header.roots.type_args, "sys.TypeArgs").is_empty());
        assert!(
            load(
                &mut pager,
                header.roots.type_constraints,
                "sys.TypeConstraints"
            )
            .is_empty()
        );

        let indexes = load(&mut pager, header.roots.indexes, "sys.Indexes");
        assert_eq!(indexes.len(), 15);
        for tuple in &indexes {
            assert!(bool_at(tuple, 4));
            assert!(bool_at(tuple, 5));
            assert!(!bool_at(tuple, 6));
            let rel = text_at(tuple, 2);
            let relation = relations
                .iter()
                .find(|row| text_at(row, 0) == rel)
                .expect("relation");
            assert_eq!(int_at(tuple, 3), int_at(relation, 3));
        }

        let key = encode_tuple_key(&[Value::Text("sys.Relations".to_owned())]).expect("key");
        assert!(
            btree::get(&mut pager, header.roots.relations, &key)
                .expect("get")
                .is_some()
        );
    }
}
