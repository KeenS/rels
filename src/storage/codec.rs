//! Tagged tuple images and memcomparable keys.
//!
//! The image is little-endian. Decimal scale and relation headings are not in it; the
//! caller passes a [`Layout`] from the catalog. Keys are a separate encoding so a B+tree
//! compares raw bytes. A sum key leads with a fixed-width variant ordinal and omits the
//! type id. Index keys are capped at [`crate::limits::MAX_ENCODED_KEY`] by the tree; this
//! module does not, because a hash key uses the same bytes.
//!
//! Tag 10 is a nested relation's root page. [`decode_tuple`] rejects it. The spill path
//! resolves it with the pager. Keys stay the inline encoding.

use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_ATTRIBUTES, MAX_TUPLE_BYTES, MAX_VALUE_NESTING};
use crate::value::{Heading, RelationValue, Tuple, Value};

const TAG_BOOL: u8 = 1;
const TAG_INT: u8 = 2;
const TAG_TEXT: u8 = 3;
const TAG_BYTES: u8 = 4;
const TAG_DEC: u8 = 5;
const TAG_TUPLE: u8 = 6;
const TAG_RELATION: u8 = 7;
const TAG_NOMINAL: u8 = 8;
const TAG_SUM: u8 = 9;
/// A relation stored in its own tree. The next `u32` is that tree's root page.
pub(crate) const TAG_REL_REF: u8 = 10;

const REL_START: u8 = 0x01;
const REL_END: u8 = 0x00;

/// What an image does not store. Decimal scale and relation headings come from here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// Tag 1.
    Bool,
    /// Tag 2.
    Int,
    /// Tag 3.
    Text,
    /// Tag 4.
    Bytes,
    /// Tag 5. The image holds only the minor units.
    Dec {
        /// Total digits, 1..=38.
        precision: u8,
        /// Fractional digits, 0..=precision.
        scale: u8,
    },
    /// Tag 6, then a tuple image.
    Tuple(Vec<Layout>),
    /// Tag 7. `heading` is restored onto the value; `columns` decode each slot.
    Relation {
        /// Heading stored on the decoded value.
        heading: Heading,
        /// One layout per attribute, in ordinal order.
        columns: Vec<Layout>,
    },
    /// Tag 8. The key encoding skips `type_id`.
    Nominal {
        /// Catalog type id the image must carry.
        type_id: u32,
        /// Representation layout.
        rep: Box<Layout>,
    },
    /// Tag 9. `variants[ordinal]` is that variant's field layouts, in declaration order.
    Sum {
        /// Instantiation id the image must carry.
        type_id: u32,
        /// Field layouts indexed by variant ordinal.
        variants: Vec<Vec<Layout>>,
    },
}

/// Whether `value` is a member of `layout`. This does not re-check decimal magnitude.
pub(crate) fn fits(layout: &Layout, value: &Value) -> bool {
    match (layout, value) {
        (Layout::Bool, Value::Bool(_))
        | (Layout::Int, Value::Int(_))
        | (Layout::Text, Value::Text(_))
        | (Layout::Bytes, Value::Bytes(_)) => true,
        (
            Layout::Dec { precision, scale },
            Value::Dec {
                precision: found_precision,
                scale: found_scale,
                ..
            },
        ) => precision == found_precision && scale == found_scale,
        (Layout::Tuple(columns), Value::Tuple(tuple)) => {
            columns.len() == tuple.len()
                && columns
                    .iter()
                    .zip(tuple.values())
                    .all(|(column, value)| fits(column, value))
        }
        (Layout::Relation { heading, columns }, Value::Relation(relation)) => {
            relation.heading() == heading
                && relation.iter().all(|tuple| {
                    tuple.len() == columns.len()
                        && columns
                            .iter()
                            .zip(tuple.values())
                            .all(|(column, value)| fits(column, value))
                })
        }
        (
            Layout::Nominal { type_id, rep },
            Value::Nominal {
                type_id: found,
                rep: inner,
            },
        ) => type_id == found && fits(rep, inner),
        (
            Layout::Sum { type_id, variants },
            Value::Sum {
                type_id: found,
                variant_ord,
                fields,
            },
        ) => {
            type_id == found
                && variants.get(*variant_ord as usize).is_some_and(|columns| {
                    columns.len() == fields.len()
                        && columns
                            .iter()
                            .zip(fields.iter())
                            .all(|(column, value)| fits(column, value))
                })
        }
        _ => false,
    }
}

/// Leaf payload. No leading tag. Fails above 1 MiB or nesting 5.
///
/// Nested relations are inline. A stored tuple that does not fit spills them
/// through [`encode_tuple_at`].
pub(crate) fn encode_tuple(tuple: &Tuple) -> Result<Vec<u8>> {
    let depth = deepen(0)?;
    encode_tuple_at(tuple, depth, &mut |_, _| Ok(None))
}

/// Leaf payload whose values sit at `depth`.
///
/// `spill` sees each relation after that relation has taken a nesting level.
/// `Ok(None)` writes the relation inline. `Ok(Some(root))` writes [`TAG_REL_REF`]
/// and that root. `depth` is the parent depth of this tuple's values.
pub(crate) fn encode_tuple_at<F>(tuple: &Tuple, depth: u32, spill: &mut F) -> Result<Vec<u8>>
where
    F: FnMut(&RelationValue, u32) -> Result<Option<u32>>,
{
    let mut buf = Buf::new();
    write_tuple_image(&mut buf, tuple, depth, spill)?;
    Ok(buf.bytes)
}

/// Depth of a stored tuple's values. Nested spill starts from the relation's own depth.
pub(crate) fn stored_tuple_depth() -> Result<u32> {
    deepen(0)
}

/// Decode a leaf payload. `columns` are the heading's layouts in ordinal order.
///
/// A relation reference is rejected. The spill path passes a [`RelLoader`].
pub(crate) fn decode_tuple(bytes: &[u8], columns: &[Layout]) -> Result<Tuple> {
    decode_tuple_with(bytes, columns, &mut RejectRefs)
}

pub(crate) fn decode_tuple_with<L: RelLoader>(
    bytes: &[u8],
    columns: &[Layout],
    loader: &mut L,
) -> Result<Tuple> {
    let depth = stored_tuple_depth()?;
    decode_tuple_at(bytes, columns, depth, loader)
}

/// Decode a tuple image whose values sit at `depth`.
pub(crate) fn decode_tuple_at<L: RelLoader>(
    bytes: &[u8],
    columns: &[Layout],
    depth: u32,
    loader: &mut L,
) -> Result<Tuple> {
    check_budget(bytes.len())?;
    let mut reader = Reader::new(bytes);
    let tuple = decode_tuple_image(&mut reader, columns, depth, loader)?;
    reader.finish()?;
    Ok(tuple)
}

/// Resolves [`TAG_REL_REF`] into the relation's tuples. The tuples are not sorted.
pub(crate) trait RelLoader {
    /// When false, a relation reference is a bad tag and [`Self::load_relation`] is not called.
    const RESOLVE: bool;

    /// Tuples stored under `root`. `depth` is that relation's nesting level.
    fn load_relation(&mut self, root: u32, columns: &[Layout], depth: u32) -> Result<Vec<Tuple>>;
}

/// Pure decode. Relation references stay a tag mismatch.
pub(crate) struct RejectRefs;

impl RelLoader for RejectRefs {
    const RESOLVE: bool = false;

    fn load_relation(
        &mut self,
        _root: u32,
        _columns: &[Layout],
        _depth: u32,
    ) -> Result<Vec<Tuple>> {
        Err(bad_tag(TAG_REL_REF))
    }
}

/// Tagged encoding of one value, including a tuple or a relation.
pub(crate) fn encode_value(value: &Value) -> Result<Vec<u8>> {
    let mut buf = Buf::new();
    write_value(&mut buf, value, 0, &mut |_, _| Ok(None))?;
    Ok(buf.bytes)
}

/// Decode one tagged value. The slice must be exactly that value.
pub(crate) fn decode_value(bytes: &[u8], layout: &Layout) -> Result<Value> {
    check_budget(bytes.len())?;
    let mut reader = Reader::new(bytes);
    let value = read_value(&mut reader, layout, 0, &mut RejectRefs)?;
    reader.finish()?;
    Ok(value)
}

/// Memcomparable form of one value. Order matches `Value: Ord` inside one type.
pub(crate) fn encode_key(value: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    write_key(&mut out, value, 0)?;
    Ok(out)
}

/// Memcomparable form of tuple slots in ordinal order. No length prefix.
pub(crate) fn encode_tuple_key(values: &[Value]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let depth = deepen(0)?;
    write_slots_key(&mut out, values, depth)?;
    Ok(out)
}

/// Inverse of [`encode_tuple_key`]. `columns` are the slots in key order.
pub(crate) fn decode_tuple_key(bytes: &[u8], columns: &[Layout]) -> Result<Vec<Value>> {
    let mut cursor = KeyCursor { bytes, pos: 0 };
    let depth = deepen(0)?;
    let values = read_slots(&mut cursor, columns, depth)?;
    if cursor.pos != cursor.bytes.len() {
        return Err(corrupt("key has trailing bytes"));
    }
    Ok(values)
}

fn write_value<F>(buf: &mut Buf, value: &Value, parent: u32, spill: &mut F) -> Result<()>
where
    F: FnMut(&RelationValue, u32) -> Result<Option<u32>>,
{
    match value {
        Value::Bool(value) => {
            check_here(parent)?;
            buf.u8(TAG_BOOL)?;
            buf.u8(u8::from(*value))?;
        }
        Value::Int(value) => {
            check_here(parent)?;
            buf.u8(TAG_INT)?;
            buf.i64(*value)?;
        }
        Value::Text(value) => {
            check_here(parent)?;
            buf.u8(TAG_TEXT)?;
            write_bytes(buf, value.as_bytes())?;
        }
        Value::Bytes(value) => {
            check_here(parent)?;
            buf.u8(TAG_BYTES)?;
            write_bytes(buf, value)?;
        }
        Value::Dec { minor, .. } => {
            check_here(parent)?;
            buf.u8(TAG_DEC)?;
            buf.i128(*minor)?;
        }
        Value::Nominal { type_id, rep } => {
            check_here(parent)?;
            buf.u8(TAG_NOMINAL)?;
            buf.u32(*type_id)?;
            write_value(buf, rep, parent, spill)?;
        }
        Value::Tuple(tuple) => {
            let depth = deepen(parent)?;
            buf.u8(TAG_TUPLE)?;
            write_tuple_image(buf, tuple, depth, spill)?;
        }
        Value::Relation(relation) => {
            let depth = deepen(parent)?;
            if let Some(root) = spill(relation, depth)? {
                buf.u8(TAG_REL_REF)?;
                buf.u32(root)?;
            } else {
                buf.u8(TAG_RELATION)?;
                write_relation(buf, relation, depth, spill)?;
            }
        }
        Value::Sum {
            type_id,
            variant_ord,
            fields,
        } => {
            let depth = deepen(parent)?;
            buf.u8(TAG_SUM)?;
            buf.u32(*type_id)?;
            buf.u32(*variant_ord)?;
            let count = u16::try_from(fields.len()).map_err(|_| {
                Error::new(
                    ErrorKind::Internal("sum fields"),
                    "field count did not fit in u16",
                )
            })?;
            buf.u16(count)?;
            for field in fields.iter() {
                write_value(buf, field, depth, spill)?;
            }
        }
    }
    Ok(())
}

fn write_tuple_image<F>(buf: &mut Buf, tuple: &Tuple, depth: u32, spill: &mut F) -> Result<()>
where
    F: FnMut(&RelationValue, u32) -> Result<Option<u32>>,
{
    if tuple.len() > MAX_ATTRIBUTES {
        return Err(too_wide(tuple.len()));
    }
    let count = u16::try_from(tuple.len()).map_err(|_| {
        Error::new(
            ErrorKind::Internal("tuple width"),
            "attribute count did not fit in u16",
        )
    })?;
    buf.u16(count)?;
    for value in tuple.values() {
        write_value(buf, value, depth, spill)?;
    }
    Ok(())
}

fn write_relation<F>(
    buf: &mut Buf,
    relation: &RelationValue,
    depth: u32,
    spill: &mut F,
) -> Result<()>
where
    F: FnMut(&RelationValue, u32) -> Result<Option<u32>>,
{
    let mark = buf.bytes.len();
    buf.u32(0)?;
    buf.u32(0)?;
    let start = buf.bytes.len();
    let mut count = 0u32;
    for tuple in relation.iter() {
        write_tuple_image(buf, tuple, depth, spill)?;
        count = count.checked_add(1).ok_or_else(|| {
            Error::new(
                ErrorKind::Internal("relation cardinality"),
                "tuple count overflowed",
            )
        })?;
    }
    let nbytes = u32::try_from(buf.bytes.len() - start).map_err(|_| {
        Error::new(
            ErrorKind::Internal("relation size"),
            "relation payload did not fit in u32",
        )
    })?;
    poke_u32(&mut buf.bytes, mark, nbytes)?;
    poke_u32(&mut buf.bytes, mark + 4, count)?;
    Ok(())
}

fn write_bytes(buf: &mut Buf, bytes: &[u8]) -> Result<()> {
    let len = u32::try_from(bytes.len()).map_err(|_| too_large(bytes.len()))?;
    buf.u32(len)?;
    buf.bytes_slice(bytes)
}

fn read_value<L: RelLoader>(
    reader: &mut Reader<'_>,
    layout: &Layout,
    parent: u32,
    loader: &mut L,
) -> Result<Value> {
    let tag = reader.u8()?;
    if tag == TAG_REL_REF {
        return read_rel_ref(reader, layout, parent, loader);
    }
    if tag != tag_of(layout) {
        return Err(bad_tag(tag));
    }
    match layout {
        Layout::Bool => {
            check_here(parent)?;
            Ok(Value::Bool(read_bool(reader)?))
        }
        Layout::Int => {
            check_here(parent)?;
            Ok(Value::Int(reader.i64()?))
        }
        Layout::Text => {
            check_here(parent)?;
            let bytes = read_len_bytes(reader)?;
            let text = std::str::from_utf8(bytes).map_err(|_| corrupt("text is not utf-8"))?;
            Ok(Value::Text(text.to_owned()))
        }
        Layout::Bytes => {
            check_here(parent)?;
            Ok(Value::Bytes(read_len_bytes(reader)?.to_vec()))
        }
        Layout::Dec { precision, scale } => {
            check_here(parent)?;
            let minor = reader.i128()?;
            Value::dec(minor, *precision, *scale)
                .map_err(|_| corrupt("decimal does not fit its type"))
        }
        Layout::Nominal { type_id, rep } => {
            check_here(parent)?;
            let found = reader.u32()?;
            if found != *type_id {
                return Err(corrupt("nominal type id does not match the layout"));
            }
            let rep = read_value(reader, rep, parent, loader)?;
            Ok(Value::Nominal {
                type_id: found,
                rep: Box::new(rep),
            })
        }
        Layout::Tuple(columns) => {
            let depth = deepen(parent)?;
            let tuple = decode_tuple_image(reader, columns, depth, loader)?;
            Ok(Value::Tuple(tuple))
        }
        Layout::Relation { heading, columns } => {
            let depth = deepen(parent)?;
            if heading.len() != columns.len() {
                return Err(Error::new(
                    ErrorKind::Internal("relation layout"),
                    "heading width does not match the column layouts",
                ));
            }
            let tuples = read_relation(reader, columns, depth, loader)?;
            relation_value(heading, tuples)
        }
        Layout::Sum { type_id, variants } => {
            let depth = deepen(parent)?;
            let found = reader.u32()?;
            if found != *type_id {
                return Err(corrupt("sum type id does not match the layout"));
            }
            let variant_ord = reader.u32()?;
            let declared = usize::try_from(variant_ord)
                .ok()
                .and_then(|index| variants.get(index));
            let Some(fields_layout) = declared else {
                return Err(corrupt("variant ordinal is outside the layout"));
            };
            let count = usize::from(reader.u16()?);
            if count != fields_layout.len() {
                return Err(corrupt("sum field count does not match the layout"));
            }
            if count > reader.remaining() {
                return Err(corrupt("truncated value"));
            }
            let mut fields = Vec::with_capacity(count);
            for field in fields_layout {
                fields.push(read_value(reader, field, depth, loader)?);
            }
            Ok(Value::Sum {
                type_id: found,
                variant_ord,
                fields: fields.into(),
            })
        }
    }
}

fn read_rel_ref<L: RelLoader>(
    reader: &mut Reader<'_>,
    layout: &Layout,
    parent: u32,
    loader: &mut L,
) -> Result<Value> {
    let Layout::Relation { heading, columns } = layout else {
        return Err(bad_tag(TAG_REL_REF));
    };
    if !L::RESOLVE {
        return Err(bad_tag(TAG_REL_REF));
    }
    if heading.len() != columns.len() {
        return Err(Error::new(
            ErrorKind::Internal("relation layout"),
            "heading width does not match the column layouts",
        ));
    }
    let depth = deepen(parent)?;
    let root = reader.u32()?;
    if root == 0 {
        return Err(corrupt("relation tree root is zero"));
    }
    let tuples = loader.load_relation(root, columns, depth)?;
    relation_value(heading, tuples)
}

fn relation_value(heading: &Heading, tuples: Vec<Tuple>) -> Result<Value> {
    let len = tuples.len();
    let relation = RelationValue::try_new(heading.clone(), tuples)
        .map_err(|_| corrupt("relation tuple width"))?;
    if relation.len() != len {
        return Err(corrupt("relation is not a sorted set"));
    }
    Ok(Value::Relation(relation))
}

fn decode_tuple_image<L: RelLoader>(
    reader: &mut Reader<'_>,
    columns: &[Layout],
    depth: u32,
    loader: &mut L,
) -> Result<Tuple> {
    let count = usize::from(reader.u16()?);
    if count > MAX_ATTRIBUTES {
        return Err(corrupt("tuple is wider than 64 attributes"));
    }
    if count != columns.len() {
        return Err(corrupt("tuple width does not match the layout"));
    }
    let mut values = Vec::with_capacity(count);
    for column in columns {
        values.push(read_value(reader, column, depth, loader)?);
    }
    Ok(Tuple::new(values))
}

fn read_relation<L: RelLoader>(
    reader: &mut Reader<'_>,
    columns: &[Layout],
    depth: u32,
    loader: &mut L,
) -> Result<Vec<Tuple>> {
    let nbytes =
        usize::try_from(reader.u32()?).map_err(|_| corrupt("relation length does not fit"))?;
    let ntuples =
        usize::try_from(reader.u32()?).map_err(|_| corrupt("relation count does not fit"))?;
    if nbytes > reader.remaining() {
        return Err(corrupt("truncated value"));
    }
    // A tuple image is at least the attribute count.
    if ntuples > 0 && nbytes / 2 < ntuples {
        return Err(corrupt("relation declares more tuples than its bytes hold"));
    }
    let window = reader.take(nbytes)?;
    let mut inner = Reader::new(window);
    let mut tuples = Vec::with_capacity(ntuples);
    let mut previous: Option<Tuple> = None;
    for _ in 0..ntuples {
        let tuple = decode_tuple_image(&mut inner, columns, depth, loader)?;
        if previous.as_ref().is_some_and(|prev| tuple <= *prev) {
            return Err(corrupt("relation is not a sorted set"));
        }
        previous = Some(tuple.clone());
        tuples.push(tuple);
    }
    inner.finish()?;
    Ok(tuples)
}

/// Relation roots stored in this tuple image, in walk order.
///
/// Each entry is `(root, columns of that relation)`. Nested references inside a
/// referenced tree are not followed; the caller scans that tree.
pub(crate) fn collect_rel_refs(
    bytes: &[u8],
    columns: &[Layout],
    out: &mut Vec<(u32, Vec<Layout>)>,
) -> Result<()> {
    check_budget(bytes.len())?;
    let mut reader = Reader::new(bytes);
    let depth = stored_tuple_depth()?;
    collect_tuple(&mut reader, columns, depth, out)?;
    reader.finish()?;
    Ok(())
}

fn collect_tuple(
    reader: &mut Reader<'_>,
    columns: &[Layout],
    depth: u32,
    out: &mut Vec<(u32, Vec<Layout>)>,
) -> Result<()> {
    let count = usize::from(reader.u16()?);
    if count > MAX_ATTRIBUTES {
        return Err(corrupt("tuple is wider than 64 attributes"));
    }
    if count != columns.len() {
        return Err(corrupt("tuple width does not match the layout"));
    }
    for column in columns {
        collect_value(reader, column, depth, out)?;
    }
    Ok(())
}

fn collect_value(
    reader: &mut Reader<'_>,
    layout: &Layout,
    parent: u32,
    out: &mut Vec<(u32, Vec<Layout>)>,
) -> Result<()> {
    let tag = reader.u8()?;
    if tag == TAG_REL_REF {
        let Layout::Relation { heading, columns } = layout else {
            return Err(bad_tag(tag));
        };
        if heading.len() != columns.len() {
            return Err(Error::new(
                ErrorKind::Internal("relation layout"),
                "heading width does not match the column layouts",
            ));
        }
        let _depth = deepen(parent)?;
        let root = reader.u32()?;
        if root == 0 {
            return Err(corrupt("relation tree root is zero"));
        }
        out.push((root, columns.clone()));
        return Ok(());
    }
    if tag != tag_of(layout) {
        return Err(bad_tag(tag));
    }
    match layout {
        Layout::Bool => {
            check_here(parent)?;
            read_bool(reader)?;
        }
        Layout::Int => {
            check_here(parent)?;
            reader.i64()?;
        }
        Layout::Text => {
            check_here(parent)?;
            read_len_bytes(reader)?;
        }
        Layout::Bytes => {
            check_here(parent)?;
            read_len_bytes(reader)?;
        }
        Layout::Dec { .. } => {
            check_here(parent)?;
            reader.i128()?;
        }
        Layout::Nominal { type_id, rep } => {
            check_here(parent)?;
            let found = reader.u32()?;
            if found != *type_id {
                return Err(corrupt("nominal type id does not match the layout"));
            }
            collect_value(reader, rep, parent, out)?;
        }
        Layout::Tuple(columns) => {
            let depth = deepen(parent)?;
            collect_tuple(reader, columns, depth, out)?;
        }
        Layout::Relation { heading, columns } => {
            let depth = deepen(parent)?;
            if heading.len() != columns.len() {
                return Err(Error::new(
                    ErrorKind::Internal("relation layout"),
                    "heading width does not match the column layouts",
                ));
            }
            collect_relation(reader, columns, depth, out)?;
        }
        Layout::Sum { type_id, variants } => {
            let depth = deepen(parent)?;
            let found = reader.u32()?;
            if found != *type_id {
                return Err(corrupt("sum type id does not match the layout"));
            }
            let variant_ord = reader.u32()?;
            let declared = usize::try_from(variant_ord)
                .ok()
                .and_then(|index| variants.get(index));
            let Some(fields_layout) = declared else {
                return Err(corrupt("variant ordinal is outside the layout"));
            };
            let count = usize::from(reader.u16()?);
            if count != fields_layout.len() {
                return Err(corrupt("sum field count does not match the layout"));
            }
            if count > reader.remaining() {
                return Err(corrupt("truncated value"));
            }
            for field in fields_layout {
                collect_value(reader, field, depth, out)?;
            }
        }
    }
    Ok(())
}

fn collect_relation(
    reader: &mut Reader<'_>,
    columns: &[Layout],
    depth: u32,
    out: &mut Vec<(u32, Vec<Layout>)>,
) -> Result<()> {
    let nbytes =
        usize::try_from(reader.u32()?).map_err(|_| corrupt("relation length does not fit"))?;
    let ntuples =
        usize::try_from(reader.u32()?).map_err(|_| corrupt("relation count does not fit"))?;
    if nbytes > reader.remaining() {
        return Err(corrupt("truncated value"));
    }
    if ntuples > 0 && nbytes / 2 < ntuples {
        return Err(corrupt("relation declares more tuples than its bytes hold"));
    }
    let window = reader.take(nbytes)?;
    let mut inner = Reader::new(window);
    for _ in 0..ntuples {
        collect_tuple(&mut inner, columns, depth, out)?;
    }
    inner.finish()?;
    Ok(())
}

fn read_bool(reader: &mut Reader<'_>) -> Result<bool> {
    match reader.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(corrupt("bool is not 0 or 1")),
    }
}

fn read_len_bytes<'a>(reader: &mut Reader<'a>) -> Result<&'a [u8]> {
    let len = usize::try_from(reader.u32()?).map_err(|_| corrupt("length does not fit"))?;
    if len > MAX_TUPLE_BYTES {
        return Err(too_large(len));
    }
    if len > reader.remaining() {
        return Err(corrupt("truncated value"));
    }
    reader.take(len)
}

fn write_key(out: &mut Vec<u8>, value: &Value, parent: u32) -> Result<()> {
    match value {
        Value::Bool(value) => {
            check_here(parent)?;
            out.push(u8::from(*value));
        }
        Value::Int(value) => {
            check_here(parent)?;
            out.extend_from_slice(&flip_i64(*value));
        }
        Value::Dec { minor, .. } => {
            check_here(parent)?;
            out.extend_from_slice(&flip_i128(*minor));
        }
        Value::Text(value) => {
            check_here(parent)?;
            write_terminated(out, value.as_bytes());
        }
        Value::Bytes(value) => {
            check_here(parent)?;
            write_terminated(out, value);
        }
        Value::Nominal { rep, .. } => {
            check_here(parent)?;
            write_key(out, rep, parent)?;
        }
        Value::Tuple(tuple) => {
            let depth = deepen(parent)?;
            write_slots_key(out, tuple.values(), depth)?;
        }
        Value::Relation(relation) => {
            let depth = deepen(parent)?;
            for tuple in relation.iter() {
                out.push(REL_START);
                write_slots_key(out, tuple.values(), depth)?;
            }
            out.push(REL_END);
        }
        Value::Sum {
            variant_ord,
            fields,
            ..
        } => {
            let depth = deepen(parent)?;
            out.extend_from_slice(&variant_ord.to_be_bytes());
            write_slots_key(out, fields, depth)?;
        }
    }
    Ok(())
}

fn write_slots_key(out: &mut Vec<u8>, values: &[Value], depth: u32) -> Result<()> {
    for value in values {
        write_key(out, value, depth)?;
    }
    Ok(())
}

struct KeyCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl KeyCursor<'_> {
    fn rest(&self) -> Result<&[u8]> {
        self.bytes
            .get(self.pos..)
            .ok_or_else(|| corrupt("key is truncated"))
    }

    fn u8(&mut self) -> Result<u8> {
        let byte = self
            .rest()?
            .first()
            .copied()
            .ok_or_else(|| corrupt("key is truncated"))?;
        self.pos += 1;
        Ok(byte)
    }

    fn take(&mut self, len: usize) -> Result<&[u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| corrupt("key is truncated"))?;
        let bytes = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| corrupt("key is truncated"))?;
        self.pos = end;
        Ok(bytes)
    }
}

fn read_slots(cursor: &mut KeyCursor<'_>, columns: &[Layout], depth: u32) -> Result<Vec<Value>> {
    let mut values = Vec::with_capacity(columns.len());
    for column in columns {
        values.push(read_key(cursor, column, depth)?);
    }
    Ok(values)
}

fn read_key(cursor: &mut KeyCursor<'_>, layout: &Layout, parent: u32) -> Result<Value> {
    match layout {
        Layout::Bool => {
            check_here(parent)?;
            match cursor.u8()? {
                0 => Ok(Value::Bool(false)),
                1 => Ok(Value::Bool(true)),
                _ => Err(corrupt("boolean key is not 0 or 1")),
            }
        }
        Layout::Int => {
            check_here(parent)?;
            let bytes: [u8; 8] = cursor
                .take(8)?
                .try_into()
                .map_err(|_| corrupt("integer key is short"))?;
            Ok(Value::Int(unflip_i64(bytes)))
        }
        Layout::Dec { precision, scale } => {
            check_here(parent)?;
            let bytes: [u8; 16] = cursor
                .take(16)?
                .try_into()
                .map_err(|_| corrupt("decimal key is short"))?;
            Ok(Value::Dec {
                minor: unflip_i128(bytes),
                precision: *precision,
                scale: *scale,
            })
        }
        Layout::Text => {
            check_here(parent)?;
            let bytes = read_terminated(cursor)?;
            let text = String::from_utf8(bytes).map_err(|_| corrupt("text key is not utf-8"))?;
            Ok(Value::Text(text))
        }
        Layout::Bytes => {
            check_here(parent)?;
            Ok(Value::Bytes(read_terminated(cursor)?))
        }
        Layout::Nominal { type_id, rep } => {
            check_here(parent)?;
            Ok(Value::Nominal {
                type_id: *type_id,
                rep: Box::new(read_key(cursor, rep, parent)?),
            })
        }
        Layout::Tuple(columns) => {
            let depth = deepen(parent)?;
            Ok(Value::Tuple(Tuple::new(read_slots(
                cursor, columns, depth,
            )?)))
        }
        Layout::Relation { heading, columns } => {
            let depth = deepen(parent)?;
            let mut tuples = Vec::new();
            loop {
                match cursor.u8()? {
                    REL_END => break,
                    REL_START => tuples.push(Tuple::new(read_slots(cursor, columns, depth)?)),
                    _ => return Err(corrupt("relation key marker is unknown")),
                }
            }
            Ok(Value::Relation(RelationValue::try_new(
                heading.clone(),
                tuples,
            )?))
        }
        Layout::Sum { type_id, variants } => {
            let depth = deepen(parent)?;
            let bytes: [u8; 4] = cursor
                .take(4)?
                .try_into()
                .map_err(|_| corrupt("sum key is short"))?;
            let variant_ord = u32::from_be_bytes(bytes);
            let Some(columns) = variants.get(variant_ord as usize) else {
                return Err(corrupt("sum key variant is outside the type"));
            };
            let fields = read_slots(cursor, columns, depth)?;
            Ok(Value::Sum {
                type_id: *type_id,
                variant_ord,
                fields: fields.into(),
            })
        }
    }
}

fn read_terminated(cursor: &mut KeyCursor<'_>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let lead = cursor.u8()?;
        if lead != 0 {
            out.push(lead);
            continue;
        }
        match cursor.u8()? {
            0 => return Ok(out),
            0xFF => out.push(0),
            _ => return Err(corrupt("terminated key has a bad escape")),
        }
    }
}

fn unflip_i64(bytes: [u8; 8]) -> i64 {
    let bits = u64::from_be_bytes(bytes) ^ (1u64 << 63);
    i64::from_le_bytes(bits.to_le_bytes())
}

fn unflip_i128(bytes: [u8; 16]) -> i128 {
    let bits = u128::from_be_bytes(bytes) ^ (1u128 << 127);
    i128::from_le_bytes(bits.to_le_bytes())
}

/// `0x00` becomes `0x00 0xFF`. The value ends with `0x00 0x00`, which cannot occur unescaped.
fn write_terminated(out: &mut Vec<u8>, payload: &[u8]) {
    for &byte in payload {
        if byte == 0 {
            out.extend_from_slice(&[0x00, 0xFF]);
        } else {
            out.push(byte);
        }
    }
    out.extend_from_slice(&[0x00, 0x00]);
}

fn flip_i64(value: i64) -> [u8; 8] {
    let bits = u64::from_le_bytes(value.to_le_bytes()) ^ (1u64 << 63);
    bits.to_be_bytes()
}

fn flip_i128(value: i128) -> [u8; 16] {
    let bits = u128::from_le_bytes(value.to_le_bytes()) ^ (1u128 << 127);
    bits.to_be_bytes()
}

fn tag_of(layout: &Layout) -> u8 {
    match layout {
        Layout::Bool => TAG_BOOL,
        Layout::Int => TAG_INT,
        Layout::Text => TAG_TEXT,
        Layout::Bytes => TAG_BYTES,
        Layout::Dec { .. } => TAG_DEC,
        Layout::Tuple(_) => TAG_TUPLE,
        Layout::Relation { .. } => TAG_RELATION,
        Layout::Nominal { .. } => TAG_NOMINAL,
        Layout::Sum { .. } => TAG_SUM,
    }
}

/// Nesting of this node. A nominal does not add a level; its representation does.
fn deepen(parent: u32) -> Result<u32> {
    let depth = parent.checked_add(1).ok_or_else(|| too_deep(u32::MAX))?;
    if depth > MAX_VALUE_NESTING {
        Err(too_deep(depth))
    } else {
        Ok(depth)
    }
}

fn check_here(parent: u32) -> Result<()> {
    if parent > MAX_VALUE_NESTING {
        Err(too_deep(parent))
    } else {
        Ok(())
    }
}

fn check_budget(len: usize) -> Result<()> {
    if len > MAX_TUPLE_BYTES {
        Err(too_large(len))
    } else {
        Ok(())
    }
}

fn too_large(bytes: usize) -> Error {
    Error::new(
        ErrorKind::TupleTooLarge { bytes },
        format!("tuple is {bytes} bytes; the maximum is {MAX_TUPLE_BYTES}"),
    )
}

fn too_deep(depth: u32) -> Error {
    Error::new(
        ErrorKind::Limits(LimitKind::Depth),
        format!("value is nested {depth} deep; the maximum is {MAX_VALUE_NESTING}"),
    )
}

fn too_wide(width: usize) -> Error {
    Error::new(
        ErrorKind::Limits(LimitKind::Tuples),
        format!("tuple has {width} attributes; the maximum is {MAX_ATTRIBUTES}"),
    )
}

fn corrupt(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Corruption { page_id: None }, message)
}

fn bad_tag(found: u8) -> Error {
    corrupt(format!("tag {found} does not match the layout"))
}

fn poke_u32(buf: &mut [u8], at: usize, value: u32) -> Result<()> {
    let end = at.checked_add(4).ok_or_else(|| {
        Error::new(
            ErrorKind::Internal("relation header"),
            "header slot overflowed",
        )
    })?;
    let Some(slot) = buf.get_mut(at..end) else {
        return Err(Error::new(
            ErrorKind::Internal("relation header"),
            "header slot is missing",
        ));
    };
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

struct Buf {
    bytes: Vec<u8>,
}

impl Buf {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn push(&mut self, data: &[u8]) -> Result<()> {
        let len = self.bytes.len().checked_add(data.len()).ok_or_else(|| {
            Error::new(ErrorKind::Internal("tuple size"), "tuple size overflowed")
        })?;
        if len > MAX_TUPLE_BYTES {
            return Err(too_large(len));
        }
        self.bytes.extend_from_slice(data);
        Ok(())
    }

    fn u8(&mut self, value: u8) -> Result<()> {
        self.push(&[value])
    }

    fn u16(&mut self, value: u16) -> Result<()> {
        self.push(&value.to_le_bytes())
    }

    fn u32(&mut self, value: u32) -> Result<()> {
        self.push(&value.to_le_bytes())
    }

    fn i64(&mut self, value: i64) -> Result<()> {
        self.push(&value.to_le_bytes())
    }

    fn i128(&mut self, value: i128) -> Result<()> {
        self.push(&value.to_le_bytes())
    }

    fn bytes_slice(&mut self, data: &[u8]) -> Result<()> {
        self.push(data)
    }
}

struct Reader<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.input.len().saturating_sub(self.pos)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        if len > self.remaining() {
            return Err(corrupt("truncated value"));
        }
        let start = self.pos;
        self.pos += len;
        Ok(&self.input[start..self.pos])
    }

    fn finish(&self) -> Result<()> {
        if self.pos != self.input.len() {
            Err(corrupt("trailing bytes"))
        } else {
            Ok(())
        }
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let bytes = self.take(N)?;
        let mut buf = [0u8; N];
        buf.copy_from_slice(bytes);
        Ok(buf)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    fn i128(&mut self) -> Result<i128> {
        Ok(i128::from_le_bytes(self.array()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{Ident, TypeRef};

    fn ident(name: &str) -> Ident {
        Ident::new(name).expect("ident")
    }

    fn named(name: &str) -> TypeRef {
        TypeRef::named(ident(name))
    }

    fn heading(pairs: Vec<(&str, TypeRef)>) -> Heading {
        Heading::try_new(
            pairs
                .into_iter()
                .map(|(name, ty)| (ident(name), ty))
                .collect(),
        )
        .expect("heading")
    }

    fn layout_of(value: &Value) -> Layout {
        match value {
            Value::Bool(_) => Layout::Bool,
            Value::Int(_) => Layout::Int,
            Value::Text(_) => Layout::Text,
            Value::Bytes(_) => Layout::Bytes,
            Value::Dec {
                precision, scale, ..
            } => Layout::Dec {
                precision: *precision,
                scale: *scale,
            },
            Value::Tuple(tuple) => Layout::Tuple(tuple.values().iter().map(layout_of).collect()),
            Value::Relation(relation) => {
                let columns = if let Some(first) = relation.iter().next() {
                    first.values().iter().map(layout_of).collect()
                } else {
                    relation
                        .heading()
                        .attrs()
                        .iter()
                        .map(|attr| layout_from_ty(&attr.ty).expect("column"))
                        .collect()
                };
                Layout::Relation {
                    heading: relation.heading().clone(),
                    columns,
                }
            }
            Value::Nominal { type_id, rep } => Layout::Nominal {
                type_id: *type_id,
                rep: Box::new(layout_of(rep)),
            },
            Value::Sum {
                type_id,
                variant_ord,
                fields,
            } => {
                let ord = usize::try_from(*variant_ord).expect("ordinal");
                let mut variants = vec![Vec::new(); ord + 1];
                variants[ord] = fields.iter().map(layout_of).collect();
                Layout::Sum {
                    type_id: *type_id,
                    variants,
                }
            }
        }
    }

    fn layout_from_ty(ty: &TypeRef) -> Result<Layout> {
        match ty {
            TypeRef::Named { name, args } if args.is_empty() => match name.as_str() {
                "Bool" => Ok(Layout::Bool),
                "Int" => Ok(Layout::Int),
                "Text" => Ok(Layout::Text),
                "Bytes" => Ok(Layout::Bytes),
                _ => Err(Error::type_error("named type needs a catalog layout")),
            },
            TypeRef::Dec { precision, scale } => Ok(Layout::Dec {
                precision: *precision,
                scale: *scale,
            }),
            TypeRef::Tuple(inner) => Ok(Layout::Tuple(columns_from_heading(inner)?)),
            TypeRef::Relation(inner) => Ok(Layout::Relation {
                heading: inner.clone(),
                columns: columns_from_heading(inner)?,
            }),
            TypeRef::Named { .. } => {
                Err(Error::type_error("type application needs a catalog layout"))
            }
        }
    }

    fn columns_from_heading(heading: &Heading) -> Result<Vec<Layout>> {
        heading
            .attrs()
            .iter()
            .map(|attr| layout_from_ty(&attr.ty))
            .collect()
    }

    fn roundtrip(value: &Value) {
        let bytes = encode_value(value).expect("encode");
        let decoded = decode_value(&bytes, &layout_of(value)).expect("decode");
        assert_eq!(&decoded, value);
        assert_eq!(encode_value(&decoded).expect("re-encode"), bytes);
    }

    fn sum(type_id: u32, variant_ord: u32, fields: Vec<Value>) -> Value {
        Value::Sum {
            type_id,
            variant_ord,
            fields: fields.into(),
        }
    }

    fn text_rel(rows: &[&str]) -> Value {
        let tuples = rows
            .iter()
            .map(|text| Tuple::new([Value::Text((*text).into())]));
        Value::Relation(
            RelationValue::try_new(heading(vec![("a", named("Text"))]), tuples).expect("relation"),
        )
    }

    fn assert_kind(err: Error, kind: ErrorKind) {
        assert_eq!(err.kind, kind, "{err}");
    }

    #[test]
    fn scalars_tuples_nominals_and_sums_roundtrip() {
        roundtrip(&Value::Bool(false));
        roundtrip(&Value::Bool(true));
        roundtrip(&Value::Int(i64::MIN));
        roundtrip(&Value::Int(0));
        roundtrip(&Value::Int(i64::MAX));
        roundtrip(&Value::dec(19_900, 18, 4).expect("dec"));
        roundtrip(&Value::Text("a\0b".into()));
        roundtrip(&Value::Bytes(vec![0x00, 0xFF, b'a']));
        roundtrip(&Value::Tuple(Tuple::new([
            Value::Int(1),
            Value::Text("London".into()),
        ])));
        roundtrip(&Value::Nominal {
            type_id: 7,
            rep: Box::new(Value::Int(5)),
        });
        roundtrip(&sum(9, 0, vec![]));
        roundtrip(&sum(9, 1, vec![Value::Int(1), Value::Text("x".into())]));
        roundtrip(&sum(9, 2, vec![sum(4, 0, vec![Value::Bool(true)])]));

        let dec = encode_value(&Value::dec(19_900, 18, 4).expect("dec")).expect("dec bytes");
        assert_eq!(dec.len(), 17);
        assert_eq!(dec[0], TAG_DEC);
        assert_eq!(
            i128::from_le_bytes(dec[1..].try_into().expect("i128")),
            19_900
        );

        let one = encode_value(&Value::Int(1)).expect("int");
        assert_eq!(one, [TAG_INT, 1, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn relations_roundtrip_and_the_leaf_image_has_no_tag() {
        roundtrip(&text_rel(&[]));
        roundtrip(&text_rel(&["aa", "b"]));
        let nested = Value::Relation(
            RelationValue::try_new(
                heading(vec![(
                    "r",
                    TypeRef::Relation(heading(vec![("a", named("Text"))])),
                )]),
                [
                    Tuple::new([text_rel(&["aa"])]),
                    Tuple::new([text_rel(&["b"])]),
                ],
            )
            .expect("nested"),
        );
        roundtrip(&nested);

        let tuple = Tuple::new([Value::Int(1), Value::Bool(false)]);
        let image = encode_tuple(&tuple).expect("tuple");
        assert_eq!(image[0], 2);
        assert_ne!(image[0], TAG_TUPLE);
        let decoded = decode_tuple(&image, &[Layout::Int, Layout::Bool]).expect("decode tuple");
        assert_eq!(decoded, tuple);
        let tagged = encode_value(&Value::Tuple(tuple)).expect("tagged");
        assert_eq!(tagged[0], TAG_TUPLE);
        assert_eq!(&tagged[1..], &image);
    }

    #[test]
    fn escape_table_matches_value_order() {
        let samples = ["", "a", "ab", "a\0", "a\0b"];
        let expect = [
            vec![0x00, 0x00],
            vec![0x61, 0x00, 0x00],
            vec![0x61, 0x62, 0x00, 0x00],
            vec![0x61, 0x00, 0xFF, 0x00, 0x00],
            vec![0x61, 0x00, 0xFF, 0x62, 0x00, 0x00],
        ];
        for (text, bytes) in samples.iter().zip(&expect) {
            assert_eq!(
                encode_key(&Value::Text((*text).into())).expect("text"),
                *bytes
            );
            assert_eq!(
                encode_key(&Value::Bytes(text.as_bytes().to_vec())).expect("bytes"),
                *bytes
            );
        }
        // Byte order, not the order the examples are listed. `"a\0"` sorts before `"ab"`.
        let mut values: Vec<Value> = samples
            .iter()
            .map(|text| Value::Text((*text).into()))
            .collect();
        values.sort();
        let keys: Vec<Vec<u8>> = values
            .iter()
            .map(|value| encode_key(value).expect("key"))
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert!(Value::Text("a\0".into()) < Value::Text("ab".into()));
        assert!(
            encode_key(&Value::Text("a\0".into())).expect("nul")
                < encode_key(&Value::Text("ab".into())).expect("ab")
        );
    }

    #[test]
    fn relation_keys_stay_prefix_free_ahead_of_the_next_component() {
        let aa = text_rel(&["aa"]);
        let bee = text_rel(&["b"]);
        assert!(aa < bee);
        assert_eq!(
            encode_key(&aa).expect("aa"),
            [0x01, 0x61, 0x61, 0x00, 0x00, 0x00]
        );
        assert_eq!(encode_key(&bee).expect("b"), [0x01, 0x62, 0x00, 0x00, 0x00]);

        let short = Value::Tuple(Tuple::new([text_rel(&["aa"]), Value::Int(0)]));
        let long = Value::Tuple(Tuple::new([text_rel(&["aa", "b"]), Value::Int(0)]));
        assert!(short < long);
        let short_key = encode_key(&short).expect("short");
        let long_key = encode_key(&long).expect("long");
        assert_eq!(
            short_key,
            [
                0x01, 0x61, 0x61, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]
        );
        assert_eq!(
            long_key,
            [
                0x01, 0x61, 0x61, 0x00, 0x00, 0x01, 0x62, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00,
            ]
        );
        assert!(short_key < long_key);
        let int_key = encode_key(&Value::Int(0)).expect("zero");
        assert!(short_key.ends_with(&int_key));
        assert!(long_key.ends_with(&int_key));

        let inner_heading = heading(vec![("a", named("Text"))]);
        let wrap = |rows: &[&str]| {
            Value::Relation(
                RelationValue::try_new(
                    heading(vec![("r", TypeRef::Relation(inner_heading.clone()))]),
                    [Tuple::new([text_rel(rows)])],
                )
                .expect("wrap"),
            )
        };
        let nested_short = Value::Tuple(Tuple::new([wrap(&["aa"]), Value::Int(0)]));
        let nested_long = Value::Tuple(Tuple::new([wrap(&["aa", "b"]), Value::Int(0)]));
        assert!(nested_short < nested_long);
        let nested_short_key = encode_key(&nested_short).expect("nested short");
        let nested_long_key = encode_key(&nested_long).expect("nested long");
        assert!(nested_short_key < nested_long_key);
        assert!(nested_short_key.ends_with(&int_key));
        assert!(nested_long_key.ends_with(&int_key));
        assert_ne!(
            &nested_short_key[..nested_short_key.len() - int_key.len()],
            &nested_long_key[..nested_long_key.len() - int_key.len()]
        );
    }

    #[test]
    fn a_unit_variant_sorts_before_a_later_variant_with_the_same_trailing_int() {
        let unit = sum(3, 0, vec![]);
        let later = sum(3, 1, vec![Value::Text("a".into())]);
        let left = [unit, Value::Int(0)];
        let right = [later, Value::Int(0)];
        assert!(Value::Tuple(Tuple::new(left.clone())) < Value::Tuple(Tuple::new(right.clone())));
        let left_key = encode_tuple_key(&left).expect("left");
        let right_key = encode_tuple_key(&right).expect("right");
        assert!(left_key < right_key);
        assert_eq!(&left_key[..4], &[0, 0, 0, 0]);
        assert_eq!(&right_key[..4], &[0, 0, 0, 1]);
        let int_key = encode_key(&Value::Int(0)).expect("zero");
        assert!(left_key.ends_with(&int_key));
        assert!(right_key.ends_with(&int_key));
        assert_eq!(
            encode_key(&Value::Tuple(Tuple::new(left))).expect("tuple"),
            left_key
        );
    }

    #[test]
    fn nominal_and_sum_keys_omit_the_type_id() {
        let sno = Value::Nominal {
            type_id: 1,
            rep: Box::new(Value::Int(5)),
        };
        let pno = Value::Nominal {
            type_id: 2,
            rep: Box::new(Value::Int(5)),
        };
        assert!(sno < pno);
        let key = encode_key(&sno).expect("sno");
        assert_eq!(key, encode_key(&pno).expect("pno"));
        assert_eq!(key, encode_key(&Value::Int(5)).expect("int"));

        let left = sum(1, 0, vec![Value::Int(4)]);
        let right = sum(2, 0, vec![Value::Int(4)]);
        assert!(left < right);
        assert_eq!(
            encode_key(&left).expect("left"),
            encode_key(&right).expect("right")
        );
    }

    #[test]
    fn tuple_keys_follow_ordinal_order_and_numeric_order() {
        let forward = [Value::Text("b".into()), Value::Text("a".into())];
        let swapped = [Value::Text("a".into()), Value::Text("b".into())];
        assert!(
            encode_tuple_key(&swapped).expect("a then b")
                < encode_tuple_key(&forward).expect("b then a")
        );

        let ints = [i64::MIN, -1, 0, 1, i64::MAX];
        let values: Vec<Value> = ints.iter().copied().map(Value::Int).collect();
        for pair in values.windows(2) {
            assert!(pair[0] < pair[1]);
            assert!(encode_key(&pair[0]).expect("left") < encode_key(&pair[1]).expect("right"));
        }
        assert_eq!(
            encode_key(&Value::Int(0)).expect("zero"),
            [0x80, 0, 0, 0, 0, 0, 0, 0]
        );

        let decs = [-2, 0, 30]
            .into_iter()
            .map(|minor| Value::dec(minor, 4, 2).expect("dec"))
            .collect::<Vec<_>>();
        for pair in decs.windows(2) {
            assert!(pair[0] < pair[1]);
            assert!(encode_key(&pair[0]).expect("left") < encode_key(&pair[1]).expect("right"));
        }
        assert!(
            encode_key(&Value::Bool(false)).expect("false")
                < encode_key(&Value::Bool(true)).expect("true")
        );
    }

    #[test]
    fn depth_five_is_rejected_and_depth_four_roundtrips() {
        let mut deep = Value::Int(1);
        for _ in 0..4 {
            deep = sum(1, 0, vec![deep]);
        }
        roundtrip(&deep);
        deep = sum(1, 0, vec![deep]);
        let err = encode_value(&deep).expect_err("sum depth");
        assert_kind(err, ErrorKind::Limits(LimitKind::Depth));
        assert!(encode_key(&deep).is_err());

        let mut nested = Value::Int(1);
        for _ in 0..4 {
            nested = Value::Tuple(Tuple::new([nested]));
        }
        roundtrip(&nested);
        nested = Value::Tuple(Tuple::new([nested]));
        assert_kind(
            encode_value(&nested).expect_err("tuple depth"),
            ErrorKind::Limits(LimitKind::Depth),
        );

        let mut relation = Value::Int(1);
        for _ in 0..4 {
            relation = Value::Relation(
                RelationValue::try_new(
                    heading(vec![("a", named("Int"))]),
                    [Tuple::new([relation])],
                )
                .expect("relation"),
            );
        }
        roundtrip(&relation);
        relation = Value::Relation(
            RelationValue::try_new(heading(vec![("a", named("Int"))]), [Tuple::new([relation])])
                .expect("relation"),
        );
        assert_kind(
            encode_value(&relation).expect_err("relation depth"),
            ErrorKind::Limits(LimitKind::Depth),
        );
    }

    #[test]
    fn a_tuple_past_one_mib_is_too_large_and_the_boundary_fits() {
        // u16 width, text tag, u32 length.
        let payload = MAX_TUPLE_BYTES - 7;
        let fitting = Tuple::new([Value::Text("a".repeat(payload))]);
        let image = encode_tuple(&fitting).expect("boundary");
        assert_eq!(image.len(), MAX_TUPLE_BYTES);
        let over = Tuple::new([Value::Text("a".repeat(payload + 1))]);
        let err = encode_tuple(&over).expect_err("over");
        assert_eq!(
            err.kind,
            ErrorKind::TupleTooLarge {
                bytes: MAX_TUPLE_BYTES + 1
            }
        );

        let claimed = u32::try_from(MAX_TUPLE_BYTES + 1).expect("cap");
        let mut huge = vec![TAG_TEXT];
        huge.extend_from_slice(&claimed.to_le_bytes());
        let err = decode_value(&huge, &Layout::Text).expect_err("over cap");
        assert!(matches!(err.kind, ErrorKind::TupleTooLarge { bytes } if bytes > MAX_TUPLE_BYTES));
    }

    #[test]
    fn hostile_bytes_are_corruption_and_do_not_allocate_a_claimed_length() {
        assert_kind(
            decode_value(&[], &Layout::Int).expect_err("empty"),
            ErrorKind::Corruption { page_id: None },
        );
        assert_kind(
            decode_value(&[TAG_INT, 1], &Layout::Int).expect_err("short"),
            ErrorKind::Corruption { page_id: None },
        );
        assert_kind(
            decode_value(&[TAG_BOOL, 2], &Layout::Bool).expect_err("bool"),
            ErrorKind::Corruption { page_id: None },
        );
        assert_kind(
            decode_value(&[TAG_TEXT, 1, 0, 0, 0, 0xFF], &Layout::Text).expect_err("utf8"),
            ErrorKind::Corruption { page_id: None },
        );
        let claimed = u32::try_from(MAX_TUPLE_BYTES + 1).expect("cap");
        let mut over = vec![TAG_TEXT];
        over.extend_from_slice(&claimed.to_le_bytes());
        assert_eq!(
            decode_value(&over, &Layout::Text)
                .expect_err("claimed")
                .kind,
            ErrorKind::TupleTooLarge {
                bytes: MAX_TUPLE_BYTES + 1
            }
        );
        assert_kind(
            decode_value(&[TAG_TEXT, 8, 0, 0, 0, b'a'], &Layout::Text).expect_err("short text"),
            ErrorKind::Corruption { page_id: None },
        );
        assert_kind(
            decode_value(&[0], &Layout::Int).expect_err("tag"),
            ErrorKind::Corruption { page_id: None },
        );
        assert_kind(
            decode_value(&[10], &Layout::Int).expect_err("unknown"),
            ErrorKind::Corruption { page_id: None },
        );
        let mut referenced = vec![1, 0, TAG_REL_REF];
        referenced.extend_from_slice(&7u32.to_le_bytes());
        let relation = Layout::Relation {
            heading: heading(vec![("n", named("Int"))]),
            columns: vec![Layout::Int],
        };
        assert_kind(
            decode_tuple(&referenced, &[relation]).expect_err("relation reference"),
            ErrorKind::Corruption { page_id: None },
        );
        let mut trailed = encode_value(&Value::Int(1)).expect("int");
        trailed.push(0);
        assert_kind(
            decode_value(&trailed, &Layout::Int).expect_err("trail"),
            ErrorKind::Corruption { page_id: None },
        );

        let wide = Tuple::new((0..65).map(|_| Value::Int(1)).collect::<Vec<_>>());
        assert_kind(
            encode_tuple(&wide).expect_err("wide"),
            ErrorKind::Limits(LimitKind::Tuples),
        );
        assert_kind(
            decode_tuple(&[65, 0], &[Layout::Int]).expect_err("hostile width"),
            ErrorKind::Corruption { page_id: None },
        );

        let bad_dec = {
            let mut bytes = vec![TAG_DEC];
            bytes.extend_from_slice(&1000i128.to_le_bytes());
            bytes
        };
        assert_kind(
            decode_value(
                &bad_dec,
                &Layout::Dec {
                    precision: 3,
                    scale: 0,
                },
            )
            .expect_err("dec"),
            ErrorKind::Corruption { page_id: None },
        );
    }

    #[test]
    fn an_unsorted_relation_or_a_wrong_field_count_is_corruption() {
        let one = int_tuple(1);
        let two = int_tuple(2);
        let mut swapped = vec![TAG_RELATION];
        swapped.extend_from_slice(&22u32.to_le_bytes());
        swapped.extend_from_slice(&2u32.to_le_bytes());
        swapped.extend_from_slice(&two);
        swapped.extend_from_slice(&one);
        let layout = Layout::Relation {
            heading: heading(vec![("n", named("Int"))]),
            columns: vec![Layout::Int],
        };
        assert_kind(
            decode_value(&swapped, &layout).expect_err("order"),
            ErrorKind::Corruption { page_id: None },
        );

        let mut dup = vec![TAG_RELATION];
        dup.extend_from_slice(&22u32.to_le_bytes());
        dup.extend_from_slice(&2u32.to_le_bytes());
        dup.extend_from_slice(&one);
        dup.extend_from_slice(&one);
        assert_kind(
            decode_value(&dup, &layout).expect_err("dup"),
            ErrorKind::Corruption { page_id: None },
        );

        let image = encode_value(&sum(9, 1, vec![Value::Int(1)])).expect("sum");
        let wrong = Layout::Sum {
            type_id: 9,
            variants: vec![vec![], vec![Layout::Int, Layout::Int]],
        };
        assert_kind(
            decode_value(&image, &wrong).expect_err("fields"),
            ErrorKind::Corruption { page_id: None },
        );
        let other_type = Layout::Sum {
            type_id: 8,
            variants: vec![vec![], vec![Layout::Int]],
        };
        assert_kind(
            decode_value(&image, &other_type).expect_err("type"),
            ErrorKind::Corruption { page_id: None },
        );
    }

    fn int_tuple(value: i64) -> Vec<u8> {
        let mut bytes = vec![1, 0, TAG_INT];
        bytes.extend_from_slice(&value.to_le_bytes());
        bytes
    }
}
