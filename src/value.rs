//! Values, headings, and relations.
//!
//! A relation is a set of tuples. A heading's equality ignores attribute order.
//! `Value` has no null. A sum is a present tagged value.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};

use crate::error::{Error, ErrorKind, Result};
use crate::limits::{DEC_PRECISION_MAX, DEC_PRECISION_MIN, MAX_ATTRIBUTES, MAX_NAME_BYTES};

/// A validated identifier. Case-sensitive. `_` is the pattern wildcard, not a name.
///
/// The only dot form is the `sys` qualifier: `sys.Relations`. The qualifier is
/// case-insensitive and is stored as lowercase `sys`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ident(String);

impl Ident {
    /// Accept `[A-Za-z_][A-Za-z0-9_]*` except the single character `_`, at most 64 bytes.
    /// Also accept `sys.` plus one such identifier.
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = canonicalize_sys(name.into());
        if name.len() > MAX_NAME_BYTES {
            return Err(Error::type_error(format!(
                "name is {} bytes; the maximum is {MAX_NAME_BYTES}",
                name.len()
            )));
        }
        if !is_ident(&name) {
            return Err(Error::type_error(format!("invalid identifier `{name}`")));
        }
        Ok(Self(name))
    }

    /// Borrow the name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A built-in spelling (`Int`, `Text`, `Bool`, `Bytes`). Those strings are identifiers.
    pub(crate) fn builtin(name: &'static str) -> Self {
        match Self::new(name) {
            Ok(name) => name,
            Err(_) => Self(name.to_owned()),
        }
    }
}

impl AsRef<str> for Ident {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for Ident {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

fn canonicalize_sys(name: String) -> String {
    let bytes = name.as_bytes();
    if bytes.len() >= 4 && bytes[3] == b'.' && name[..3].eq_ignore_ascii_case("sys") {
        let mut out = String::from("sys.");
        out.push_str(&name[4..]);
        out
    } else {
        name
    }
}

fn is_ident(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("sys.") {
        return is_plain_ident(rest);
    }
    is_plain_ident(name)
}

fn is_plain_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if name == "_" {
        return false;
    }
    let first_ok = first.is_ascii_alphabetic() || first == '_';
    first_ok && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A type written in a heading or a constructor.
///
/// `Option<Int>` is `Named { name: "Option", args: [Named { name: "Int", args: [] }] }`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TypeRef {
    /// A named type, possibly applied to type arguments.
    Named {
        /// Type or template name.
        name: Ident,
        /// Empty for a monomorphic type.
        args: Vec<TypeRef>,
    },
    /// Exact decimal. `precision` is 1..=38 and `scale` is 0..=precision.
    Dec {
        /// Total digits.
        precision: u8,
        /// Digits after the decimal point.
        scale: u8,
    },
    /// Anonymous product. Attribute order is not part of equality.
    Relation(Heading),
    /// Anonymous product of one tuple.
    Tuple(Heading),
}

impl TypeRef {
    /// A monomorphic named type.
    pub fn named(name: Ident) -> Self {
        Self::Named {
            name,
            args: Vec::new(),
        }
    }

    /// `name<args…>`.
    pub fn app(name: Ident, args: Vec<TypeRef>) -> Self {
        Self::Named { name, args }
    }

    /// Check `Dec` bounds. This does not allocate a catalog row.
    pub fn dec(precision: u8, scale: u8) -> Result<Self> {
        if !(DEC_PRECISION_MIN..=DEC_PRECISION_MAX).contains(&precision) || scale > precision {
            return Err(Error::type_error(format!(
                "Dec({precision}, {scale}) is outside precision {DEC_PRECISION_MIN}..={DEC_PRECISION_MAX} and scale 0..=precision"
            )));
        }
        Ok(Self::Dec { precision, scale })
    }
}

/// One heading attribute. `ordinal` is the tuple slot. Equality of headings ignores it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Attribute {
    /// Attribute name.
    pub name: Ident,
    /// Attribute type.
    pub ty: TypeRef,
    /// Slot in a stored tuple. Declaration order.
    pub ordinal: u16,
}

/// A set of attribute name/type pairs. Stored in ordinal order.
#[derive(Clone, Debug)]
pub struct Heading {
    attrs: Vec<Attribute>,
}

impl Heading {
    /// Build a heading. Input order becomes the ordinals. Duplicate names are a type error.
    pub fn try_new(attrs: Vec<(Ident, TypeRef)>) -> Result<Self> {
        if attrs.len() > MAX_ATTRIBUTES {
            return Err(Error::new(
                ErrorKind::Limits(crate::error::LimitKind::Tuples),
                format!(
                    "heading has {} attributes; the maximum is {MAX_ATTRIBUTES}",
                    attrs.len()
                ),
            ));
        }
        let mut seen = BTreeSet::new();
        let mut stored = Vec::with_capacity(attrs.len());
        for (ordinal, (name, ty)) in attrs.into_iter().enumerate() {
            if !seen.insert(name.clone()) {
                return Err(Error::type_error(format!("duplicate attribute `{name}`")));
            }
            stored.push(Attribute {
                name,
                ty,
                ordinal: u16::try_from(ordinal).map_err(|_| {
                    Error::new(
                        ErrorKind::Internal("heading ordinal"),
                        "attribute ordinal did not fit in u16",
                    )
                })?,
            });
        }
        Ok(Self { attrs: stored })
    }

    /// The empty heading of `TABLE_DEE` and `TABLE_DUM`.
    pub fn empty() -> Self {
        Self { attrs: Vec::new() }
    }

    /// Attributes in ordinal order.
    pub fn attrs(&self) -> &[Attribute] {
        &self.attrs
    }

    /// Find an attribute by name.
    pub fn get(&self, name: &Ident) -> Option<&Attribute> {
        self.attrs.iter().find(|attr| &attr.name == name)
    }

    /// Number of attributes.
    pub fn len(&self) -> usize {
        self.attrs.len()
    }

    /// No attributes.
    pub fn is_empty(&self) -> bool {
        self.attrs.is_empty()
    }

    fn by_name(&self) -> Vec<&Attribute> {
        let mut attrs: Vec<&Attribute> = self.attrs.iter().collect();
        attrs.sort_by(|left, right| left.name.cmp(&right.name));
        attrs
    }
}

impl PartialEq for Heading {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Heading {}

impl PartialOrd for Heading {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Heading {
    fn cmp(&self, other: &Self) -> Ordering {
        let left = self.by_name();
        let right = other.by_name();
        left.len().cmp(&right.len()).then_with(|| {
            for (l, r) in left.into_iter().zip(right) {
                let order = l.name.cmp(&r.name).then_with(|| l.ty.cmp(&r.ty));
                if order != Ordering::Equal {
                    return order;
                }
            }
            Ordering::Equal
        })
    }
}

impl Hash for Heading {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let attrs = self.by_name();
        attrs.len().hash(state);
        for attr in attrs {
            attr.name.hash(state);
            attr.ty.hash(state);
        }
    }
}

/// One tuple. Slots are parallel to a heading's ordinals. The heading is not stored here.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tuple {
    values: Box<[Value]>,
}

impl Tuple {
    /// A tuple with these slots, in ordinal order.
    pub fn new(values: impl Into<Box<[Value]>>) -> Self {
        Self {
            values: values.into(),
        }
    }

    /// Slots in ordinal order.
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// Number of slots.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// The empty tuple.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// A scalar, a tuple, a relation, a nominal, or a sum. There is no null.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Value {
    /// Boolean.
    Bool(bool),
    /// Signed 64-bit integer.
    Int(i64),
    /// Exact decimal in minor units. Same scale compares numerically.
    Dec {
        /// Scaled integer. The scale lives on the type as well as here.
        minor: i128,
        /// Total digits, 1..=38.
        precision: u8,
        /// Fractional digits, 0..=precision.
        scale: u8,
    },
    /// UTF-8 text. Order is raw byte order.
    Text(String),
    /// Raw bytes. Order is raw byte order.
    Bytes(Vec<u8>),
    /// A possrep value. `type_id` distinguishes `Sno` from `Pno` in a heterogeneous set.
    Nominal {
        /// Catalog type id.
        type_id: u32,
        /// The single representation component.
        rep: Box<Value>,
    },
    /// Positional product. The heading that names the slots lives outside the value.
    Tuple(Tuple),
    /// A set of tuples.
    Relation(RelationValue),
    /// A sum. Order is `type_id`, then `variant_ord`, then `fields`.
    Sum {
        /// Instantiation type id, not the generic template id.
        type_id: u32,
        /// Declaration index of the variant.
        variant_ord: u32,
        /// Fields in declaration order.
        fields: Box<[Value]>,
    },
}

impl Value {
    /// A checked decimal. Magnitude must be strictly less than `10^precision`.
    pub fn dec(minor: i128, precision: u8, scale: u8) -> Result<Self> {
        let _ = TypeRef::dec(precision, scale)?;
        let limit = 10i128.checked_pow(u32::from(precision)).ok_or_else(|| {
            Error::new(
                ErrorKind::Internal("dec limit"),
                "10^precision did not fit in i128",
            )
        })?;
        let magnitude = match minor.checked_abs() {
            Some(magnitude) => magnitude,
            // `i128::MIN` is far larger than `10^38`.
            None => {
                return Err(Error::type_error(
                    "Dec magnitude does not fit the precision",
                ));
            }
        };
        if magnitude >= limit {
            return Err(Error::type_error(format!(
                "Dec magnitude does not fit precision {precision}"
            )));
        }
        Ok(Self::Dec {
            minor,
            precision,
            scale,
        })
    }
}

/// A relation value: a heading plus a set of tuples.
#[derive(Clone, Debug)]
pub struct RelationValue {
    heading: Heading,
    tuples: BTreeSet<Tuple>,
}

impl RelationValue {
    /// Build a set. A duplicate tuple is stored once. A tuple width that is not the heading width is a type error.
    pub fn try_new(heading: Heading, tuples: impl IntoIterator<Item = Tuple>) -> Result<Self> {
        let width = heading.len();
        let mut set = BTreeSet::new();
        for tuple in tuples {
            if tuple.len() != width {
                return Err(Error::type_error(format!(
                    "tuple has {} slots; the heading has {width}",
                    tuple.len()
                )));
            }
            set.insert(tuple);
        }
        Ok(Self {
            heading,
            tuples: set,
        })
    }

    /// Heading, in this value's ordinal order.
    pub fn heading(&self) -> &Heading {
        &self.heading
    }

    /// Tuples in this value's physical order. That order is not an algebraic operator.
    pub fn iter(&self) -> impl Iterator<Item = &Tuple> {
        self.tuples.iter()
    }

    /// How many distinct tuples.
    pub fn len(&self) -> usize {
        self.tuples.len()
    }

    /// No tuples.
    pub fn is_empty(&self) -> bool {
        self.tuples.is_empty()
    }

    /// Physical order as a vector. Not a query operator.
    pub fn sorted(&self) -> Vec<Tuple> {
        self.tuples.iter().cloned().collect()
    }

    /// Tuples permuted into attribute-name order, then sorted. Ordinals do not appear.
    fn logical_rows(&self) -> Vec<Vec<Value>> {
        let mut order: Vec<usize> = (0..self.heading.len()).collect();
        order.sort_by(|&left, &right| {
            self.heading.attrs()[left]
                .name
                .cmp(&self.heading.attrs()[right].name)
        });
        let mut rows: Vec<Vec<Value>> = self
            .tuples
            .iter()
            .map(|tuple| {
                order
                    .iter()
                    .map(|&index| tuple.values()[index].clone())
                    .collect()
            })
            .collect();
        rows.sort();
        rows
    }
}

impl PartialEq for RelationValue {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for RelationValue {}

impl PartialOrd for RelationValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RelationValue {
    fn cmp(&self, other: &Self) -> Ordering {
        self.heading
            .cmp(&other.heading)
            .then_with(|| self.logical_rows().cmp(&other.logical_rows()))
    }
}

impl Hash for RelationValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.heading.hash(state);
        let rows = self.logical_rows();
        rows.len().hash(state);
        for row in rows {
            row.hash(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(name: &str) -> Ident {
        Ident::new(name).expect("ident")
    }

    fn text_ty() -> TypeRef {
        TypeRef::named(ident("Text"))
    }

    fn int_ty() -> TypeRef {
        TypeRef::named(ident("Int"))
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

    #[test]
    fn heading_equality_ignores_ordinals() {
        let left = heading(vec![("city", text_ty()), ("status", int_ty())]);
        let right = heading(vec![("status", int_ty()), ("city", text_ty())]);
        assert_eq!(left, right);
        assert!(left.cmp(&right).is_eq());
        assert_eq!(left.attrs()[0].name.as_str(), "city");
        assert_eq!(right.attrs()[0].name.as_str(), "status");
    }

    #[test]
    fn heading_inequality_sees_types_and_names() {
        let city_text = heading(vec![("city", text_ty())]);
        let city_int = heading(vec![("city", int_ty())]);
        let status = heading(vec![("status", int_ty())]);
        assert_ne!(city_text, city_int);
        assert_ne!(city_text, status);
    }

    #[test]
    fn heading_rejects_duplicates_and_width() {
        let err = Heading::try_new(vec![(ident("city"), text_ty()), (ident("city"), text_ty())])
            .expect_err("duplicate");
        assert!(matches!(err.kind, ErrorKind::Type));

        let wide = (0..=64)
            .map(|n| (Ident::new(format!("a{n}")).expect("name"), int_ty()))
            .collect();
        let err = Heading::try_new(wide).expect_err("width");
        assert!(matches!(
            err.kind,
            ErrorKind::Limits(crate::error::LimitKind::Tuples)
        ));
        assert!(Heading::empty().is_empty());
    }

    #[test]
    fn ident_rules() {
        assert!(Ident::new("_").is_err());
        assert!(Ident::new("").is_err());
        assert!(Ident::new("a.b").is_err());
        assert!(Ident::new("1a").is_err());
        assert!(Ident::new("sno").is_ok());
        assert!(Ident::new("_sno").is_ok());
        let long = "a".repeat(MAX_NAME_BYTES + 1);
        assert!(Ident::new(long).is_err());
        assert!(Ident::new("a".repeat(MAX_NAME_BYTES)).is_ok());
        assert_eq!(
            Ident::new("SYS.Relations").expect("sys").as_str(),
            "sys.Relations"
        );
        assert!(Ident::new("sys.").is_err());
        assert!(Ident::new("sys.a.b").is_err());
    }

    #[test]
    fn sum_order_is_declaration_index_then_fields() {
        let circle = Value::Sum {
            type_id: 1,
            variant_ord: 0,
            fields: Box::new([Value::Int(1)]),
        };
        let rect = Value::Sum {
            type_id: 1,
            variant_ord: 1,
            fields: Box::new([Value::Int(1), Value::Int(1)]),
        };
        let point = Value::Sum {
            type_id: 1,
            variant_ord: 2,
            fields: Box::new([]),
        };
        assert!(circle < rect);
        assert!(rect < point);

        let none = Value::Sum {
            type_id: 20,
            variant_ord: 0,
            fields: Box::new([]),
        };
        let some = Value::Sum {
            type_id: 20,
            variant_ord: 1,
            fields: Box::new([Value::Int(0)]),
        };
        assert!(none < some);

        let other_none = Value::Sum {
            type_id: 21,
            variant_ord: 0,
            fields: Box::new([]),
        };
        assert!(none < other_none);
    }

    #[test]
    fn scalar_order_matches_the_domain() {
        assert!(Value::Bool(false) < Value::Bool(true));
        assert!(Value::Int(i64::MIN) < Value::Int(0));
        assert!(Value::Int(0) < Value::Int(i64::MAX));
        assert!(Value::Text("a".into()) < Value::Text("ab".into()));
        assert!(Value::Text("ab".into()) < Value::Text("b".into()));
        assert!(Value::Bytes(vec![0x00]) < Value::Bytes(vec![0x00, 0x01]));
    }

    #[test]
    fn dec_checks_precision_and_magnitude() {
        assert!(Value::dec(999, 3, 2).is_ok());
        assert!(Value::dec(1000, 3, 0).is_err());
        assert!(Value::dec(1, 0, 0).is_err());
        assert!(Value::dec(1, 4, 5).is_err());
        assert!(Value::dec(-50, 2, 2).is_ok());
    }

    #[test]
    fn relation_is_a_set_and_ignores_heading_ordinals() {
        let left_h = heading(vec![("city", text_ty()), ("status", int_ty())]);
        let right_h = heading(vec![("status", int_ty()), ("city", text_ty())]);
        let left = RelationValue::try_new(
            left_h,
            [
                Tuple::new([Value::Text("London".into()), Value::Int(20)]),
                Tuple::new([Value::Text("London".into()), Value::Int(20)]),
            ],
        )
        .expect("left");
        let right = RelationValue::try_new(
            right_h,
            [Tuple::new([Value::Int(20), Value::Text("London".into())])],
        )
        .expect("right");
        assert_eq!(left.len(), 1);
        assert_eq!(left, right);

        let bad = RelationValue::try_new(Heading::empty(), [Tuple::new([Value::Int(1)])]);
        assert!(matches!(bad.expect_err("width").kind, ErrorKind::Type));
    }
}
