//! Attribute layouts for stored types.
//!
//! Built-ins stay the scalar tags. A possrep is nominal. A monomorphic sum or an
//! instantiation is a sum whose variants are indexed by ordinal. Nesting follows
//! the value codec: past [`MAX_VALUE_NESTING`] the field list is empty, so a
//! recursive `Tree<Int>` layout stays finite.

use std::collections::HashMap;

use crate::ast::print::is_keyword;
use crate::error::{Error, ErrorKind, Result};
use crate::limits::{DEC_PRECISION_MAX, DEC_PRECISION_MIN, MAX_VALUE_NESTING};
use crate::parse::parse_type_only;
use crate::storage::codec::Layout;
use crate::storage::pager::Pager;
use crate::storage::vfs::Storage;
use crate::value::{Heading, TypeRef};

use super::bootstrap::catalog_rows;

struct Scalar {
    type_id: u32,
    rep: String,
    arity: i64,
    template: String,
    precision: i64,
    scale: i64,
}

/// `(position, field type, field kind)`.
type FieldRow = (i64, String, String);

struct Graph {
    scalars: HashMap<String, Scalar>,
    /// `(ordinal, variant name)` in the order the rows were read.
    variants: HashMap<String, Vec<(i64, String)>>,
    /// `(type, variant)` to that variant's fields.
    fields: HashMap<(String, String), Vec<FieldRow>>,
}

/// Canonical catalog spelling. `Dec(p,s)` and `Option<Int>` have no spaces.
pub(crate) fn spell_type(ty: &TypeRef) -> String {
    match ty {
        TypeRef::Named { name, args } if args.is_empty() => spell_name(name.as_str()),
        TypeRef::Named { name, args } => {
            let mut out = spell_name(name.as_str());
            out.push('<');
            for (index, arg) in args.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&spell_type(arg));
            }
            out.push('>');
            out
        }
        TypeRef::Dec { precision, scale } => format!("Dec({precision},{scale})"),
        TypeRef::Relation(heading) => spell_heading("RELATION", heading),
        TypeRef::Tuple(heading) => spell_heading("TUPLE", heading),
    }
}

/// Layout of a catalog type name. Built-ins do not read the catalog.
pub(crate) fn layout_of<S: Storage>(pager: &mut Pager<S>, name: &str) -> Result<Layout> {
    if let Some(layout) = builtin_layout(name) {
        return Ok(layout);
    }
    let ty =
        parse_type_only(name).map_err(|_| Error::type_error(format!("unknown type `{name}`")))?;
    if !needs_catalog(&ty) {
        let mut cache = HashMap::new();
        return layout_ty(None, &ty, 1, &mut cache);
    }
    let graph = Graph::load(pager)?;
    let mut cache = HashMap::new();
    layout_ty(Some(&graph), &ty, 1, &mut cache)
}

fn spell_name(name: &str) -> String {
    if matches!(name, "Bool" | "Int" | "Text" | "Bytes") || !is_keyword(name) {
        name.to_owned()
    } else {
        format!("`{name}`")
    }
}

fn spell_heading(kind: &str, heading: &Heading) -> String {
    let mut out = String::from(kind);
    out.push('{');
    for (index, attr) in heading.attrs().iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&spell_name(attr.name.as_str()));
        out.push(' ');
        out.push_str(&spell_type(&attr.ty));
    }
    out.push('}');
    out
}

fn builtin_layout(name: &str) -> Option<Layout> {
    match name {
        "Bool" => Some(Layout::Bool),
        "Int" => Some(Layout::Int),
        "Text" => Some(Layout::Text),
        "Bytes" => Some(Layout::Bytes),
        _ => None,
    }
}

fn needs_catalog(ty: &TypeRef) -> bool {
    match ty {
        TypeRef::Dec { .. } => false,
        TypeRef::Named { name, args } => {
            !matches!(name.as_str(), "Bool" | "Int" | "Text" | "Bytes")
                || args.iter().any(needs_catalog)
        }
        TypeRef::Tuple(heading) | TypeRef::Relation(heading) => {
            heading.attrs().iter().any(|attr| needs_catalog(&attr.ty))
        }
    }
}

fn layout_ty(
    graph: Option<&Graph>,
    ty: &TypeRef,
    parent: u32,
    cache: &mut HashMap<(String, u32), Layout>,
) -> Result<Layout> {
    if parent > MAX_VALUE_NESTING {
        return Ok(Layout::Bool);
    }
    let key = (spell_type(ty), parent);
    if let Some(hit) = cache.get(&key) {
        return Ok(hit.clone());
    }
    let built = layout_fresh(graph, ty, parent, cache)?;
    cache.insert(key, built.clone());
    Ok(built)
}

fn layout_fresh(
    graph: Option<&Graph>,
    ty: &TypeRef,
    parent: u32,
    cache: &mut HashMap<(String, u32), Layout>,
) -> Result<Layout> {
    match ty {
        TypeRef::Named { name, args } if args.is_empty() => match name.as_str() {
            "Bool" => Ok(Layout::Bool),
            "Int" => Ok(Layout::Int),
            "Text" => Ok(Layout::Text),
            "Bytes" => Ok(Layout::Bytes),
            _ => layout_named(graph, &spell_type(ty), parent, cache),
        },
        TypeRef::Dec { precision, scale } => Ok(Layout::Dec {
            precision: *precision,
            scale: *scale,
        }),
        TypeRef::Tuple(heading) => {
            if parent >= MAX_VALUE_NESTING {
                return Ok(Layout::Tuple(Vec::new()));
            }
            let mut columns = Vec::with_capacity(heading.len());
            for attr in heading.attrs() {
                columns.push(layout_ty(graph, &attr.ty, parent + 1, cache)?);
            }
            Ok(Layout::Tuple(columns))
        }
        TypeRef::Relation(heading) => {
            if parent >= MAX_VALUE_NESTING {
                return Ok(Layout::Relation {
                    heading: heading.clone(),
                    columns: Vec::new(),
                });
            }
            let mut columns = Vec::with_capacity(heading.len());
            for attr in heading.attrs() {
                columns.push(layout_ty(graph, &attr.ty, parent + 1, cache)?);
            }
            Ok(Layout::Relation {
                heading: heading.clone(),
                columns,
            })
        }
        TypeRef::Named { .. } => layout_named(graph, &spell_type(ty), parent, cache),
    }
}

fn layout_named(
    graph: Option<&Graph>,
    spell: &str,
    parent: u32,
    cache: &mut HashMap<(String, u32), Layout>,
) -> Result<Layout> {
    let Some(graph) = graph else {
        return Err(Error::type_error(format!("unknown type `{spell}`")));
    };
    let Some(scalar) = graph.scalars.get(spell) else {
        return Err(Error::type_error(format!("unknown type `{spell}`")));
    };
    if scalar.rep == "union" {
        if scalar.arity > 0 && scalar.template.is_empty() {
            return Err(Error::type_error(format!(
                "type `{spell}` is not a value type"
            )));
        }
        return layout_sum(graph, scalar, spell, parent, cache);
    }
    let rep = primitive(&scalar.rep, scalar.precision, scalar.scale)?;
    Ok(Layout::Nominal {
        type_id: scalar.type_id,
        rep: Box::new(rep),
    })
}

fn layout_sum(
    graph: &Graph,
    scalar: &Scalar,
    spell: &str,
    parent: u32,
    cache: &mut HashMap<(String, u32), Layout>,
) -> Result<Layout> {
    let Some(variants) = graph.variants.get(spell) else {
        return Err(corrupt("catalog variant"));
    };
    let mut ordered = variants.clone();
    ordered.sort_by_key(|(ordinal, _)| *ordinal);
    let mut laid = Vec::with_capacity(ordered.len());
    for (expected, (ordinal, variant)) in ordered.iter().enumerate() {
        let at = usize::try_from(*ordinal).map_err(|_| corrupt("catalog variant"))?;
        if at != expected {
            return Err(corrupt("catalog variant"));
        }
        if parent >= MAX_VALUE_NESTING {
            laid.push(Vec::new());
            continue;
        }
        laid.push(layout_fields(graph, spell, variant, parent + 1, cache)?);
    }
    if laid.is_empty() {
        return Err(corrupt("catalog variant"));
    }
    Ok(Layout::Sum {
        type_id: scalar.type_id,
        variants: laid,
    })
}

fn layout_fields(
    graph: &Graph,
    type_name: &str,
    variant: &str,
    parent: u32,
    cache: &mut HashMap<(String, u32), Layout>,
) -> Result<Vec<Layout>> {
    let mut fields = graph
        .fields
        .get(&(type_name.to_owned(), variant.to_owned()))
        .cloned()
        .unwrap_or_default();
    fields.sort_by_key(|(position, _, _)| *position);
    let mut out = Vec::with_capacity(fields.len());
    for (expected, (position, field_type, kind)) in fields.iter().enumerate() {
        let at = usize::try_from(*position).map_err(|_| corrupt("catalog field"))?;
        if at != expected || kind != "type" {
            return Err(corrupt("catalog field"));
        }
        let ty = parse_type_only(field_type).map_err(|_| corrupt("catalog type"))?;
        out.push(layout_ty(Some(graph), &ty, parent, cache)?);
    }
    Ok(out)
}

fn primitive(rep: &str, precision: i64, scale: i64) -> Result<Layout> {
    match rep {
        "bool" => Ok(Layout::Bool),
        "int" => Ok(Layout::Int),
        "text" => Ok(Layout::Text),
        "bytes" => Ok(Layout::Bytes),
        "dec" => {
            let precision = u8::try_from(precision).map_err(|_| corrupt("catalog type"))?;
            let scale = u8::try_from(scale).map_err(|_| corrupt("catalog type"))?;
            if !(DEC_PRECISION_MIN..=DEC_PRECISION_MAX).contains(&precision) || scale > precision {
                return Err(corrupt("catalog type"));
            }
            Ok(Layout::Dec { precision, scale })
        }
        _ => Err(corrupt("catalog type")),
    }
}

impl Graph {
    fn load<S: Storage>(pager: &mut Pager<S>) -> Result<Self> {
        let mut scalars = HashMap::new();
        for row in catalog_rows(pager, "sys.ScalarTypes")? {
            let name = text(&row, 0)?;
            let type_id =
                u32::try_from(int_field(&row, 1)?).map_err(|_| corrupt("catalog type"))?;
            scalars.insert(
                name,
                Scalar {
                    type_id,
                    rep: text(&row, 2)?,
                    arity: int_field(&row, 3)?,
                    template: text(&row, 4)?,
                    precision: int_field(&row, 5)?,
                    scale: int_field(&row, 6)?,
                },
            );
        }
        let mut variants: HashMap<String, Vec<(i64, String)>> = HashMap::new();
        for row in catalog_rows(pager, "sys.Variants")? {
            variants
                .entry(text(&row, 0)?)
                .or_default()
                .push((int_field(&row, 2)?, text(&row, 1)?));
        }
        let mut fields: HashMap<(String, String), Vec<FieldRow>> = HashMap::new();
        for row in catalog_rows(pager, "sys.VariantFields")? {
            fields
                .entry((text(&row, 0)?, text(&row, 1)?))
                .or_default()
                .push((int_field(&row, 2)?, text(&row, 4)?, text(&row, 5)?));
        }
        Ok(Self {
            scalars,
            variants,
            fields,
        })
    }
}

fn text(tuple: &crate::value::Tuple, index: usize) -> Result<String> {
    match tuple.values().get(index) {
        Some(crate::value::Value::Text(value)) => Ok(value.clone()),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn int_field(tuple: &crate::value::Tuple, index: usize) -> Result<i64> {
    match tuple.values().get(index) {
        Some(crate::value::Value::Int(value)) => Ok(*value),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn corrupt(message: &'static str) -> Error {
    Error::new(ErrorKind::Corruption { page_id: None }, message)
}
