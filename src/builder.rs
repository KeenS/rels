//! Query builder. Methods return AST nodes. They do not format source text.
//!
//! `finish` and the statement constructors return [`Result`](crate::Result). A
//! name that is not an identifier is [`ErrorKind::Type`](crate::ErrorKind::Type),
//! not a panic. [`CheckedRel`] checks headings against a [`CatalogSnapshot`].
//! Pattern binders, `THE`, and parameters stay for bind.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{
    AggFunc, AggItem, BinOp, BoolExpr, CaseArm, CmpOp, Pattern, ProjectList, RelExpr, ScalarExpr,
    Statement, TupleLit, TypeDef, VariantDef, Write,
};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_TYPE_APP_DEPTH, MAX_TYPE_PARAMS};
use crate::value::{Heading, Ident, TypeRef};

/// Unchecked relation expression. Invalid identifiers surface at [`RelBuilder::finish`].
#[derive(Clone, Debug)]
pub struct RelBuilder {
    expr: Result<RelExpr>,
}

/// One tuple of an inferred relation literal.
#[derive(Clone, Debug)]
pub struct TupleBuilder {
    fields: Result<Vec<(Ident, ScalarExpr)>>,
}

impl Default for TupleBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl TupleBuilder {
    /// An empty field list.
    pub fn new() -> Self {
        Self {
            fields: Ok(Vec::new()),
        }
    }

    /// Append one named field.
    pub fn field(mut self, name: &str, expr: ScalarExpr) -> Self {
        self.fields = self.fields.and_then(|mut fields| {
            let name = Ident::new(name)?;
            if fields.iter().any(|(existing, _)| existing == &name) {
                return Err(Error::type_error(format!("duplicate field `{name}`")));
            }
            fields.push((name, expr));
            Ok(fields)
        });
        self
    }
}

/// A stored relation name.
pub fn rel(name: &str) -> RelBuilder {
    RelBuilder {
        expr: Ident::new(name).map(RelExpr::Var),
    }
}

/// `TABLE_DEE`.
pub fn dee() -> RelBuilder {
    RelBuilder {
        expr: Ok(RelExpr::Dee),
    }
}

/// `TABLE_DUM`.
pub fn dum() -> RelBuilder {
    RelBuilder {
        expr: Ok(RelExpr::Dum),
    }
}

/// Inferred `RELATION { TUPLE … }`. Zero tuples is a type error.
pub fn relation(tuples: Vec<TupleBuilder>) -> RelBuilder {
    RelBuilder {
        expr: build_relation(tuples),
    }
}

fn build_relation(tuples: Vec<TupleBuilder>) -> Result<RelExpr> {
    if tuples.is_empty() {
        return Err(Error::type_error(
            "an inferred relation literal needs at least one tuple",
        ));
    }
    let mut built = Vec::with_capacity(tuples.len());
    for tuple in tuples {
        let fields = tuple.fields?;
        if fields.is_empty() {
            return Err(Error::type_error(
                "a tuple in a relation literal needs a field",
            ));
        }
        built.push(TupleLit { fields });
    }
    let first: Vec<&Ident> = built[0].fields.iter().map(|(name, _)| name).collect();
    for tuple in built.iter().skip(1) {
        let same = tuple.fields.len() == first.len()
            && tuple
                .fields
                .iter()
                .map(|(name, _)| name)
                .zip(first.iter().copied())
                .all(|(name, expected)| name == expected);
        if !same {
            return Err(Error::type_error(
                "tuples in one literal must use the same field names in the same order",
            ));
        }
    }
    Ok(RelExpr::Literal {
        heading: None,
        tuples: built,
    })
}

impl RelBuilder {
    fn map(self, f: impl FnOnce(RelExpr) -> Result<RelExpr>) -> Self {
        Self {
            expr: self.expr.and_then(f),
        }
    }

    fn zip(self, rhs: Self, f: impl FnOnce(RelExpr, RelExpr) -> RelExpr) -> Self {
        Self {
            expr: match (self.expr, rhs.expr) {
                (Ok(left), Ok(right)) => Ok(f(left, right)),
                (Err(err), _) | (_, Err(err)) => Err(err),
            },
        }
    }

    /// `WHERE`.
    pub fn restrict(self, pred: BoolExpr) -> Self {
        self.map(|input| {
            Ok(RelExpr::Restrict {
                input: Box::new(input),
                pred: Box::new(pred),
            })
        })
    }

    /// Natural join.
    pub fn join(self, rhs: Self) -> Self {
        self.zip(rhs, |left, right| {
            RelExpr::Join(Box::new(left), Box::new(right))
        })
    }

    /// Cartesian product.
    pub fn times(self, rhs: Self) -> Self {
        self.zip(rhs, |left, right| {
            RelExpr::Times(Box::new(left), Box::new(right))
        })
    }

    /// Semijoin.
    pub fn matching(self, rhs: Self) -> Self {
        self.zip(rhs, |left, right| {
            RelExpr::Matching(Box::new(left), Box::new(right))
        })
    }

    /// Antijoin.
    pub fn not_matching(self, rhs: Self) -> Self {
        self.zip(rhs, |left, right| {
            RelExpr::NotMatching(Box::new(left), Box::new(right))
        })
    }

    /// Set union.
    pub fn union(self, rhs: Self) -> Self {
        self.zip(rhs, |left, right| {
            RelExpr::Union(Box::new(left), Box::new(right))
        })
    }

    /// Set difference.
    pub fn minus(self, rhs: Self) -> Self {
        self.zip(rhs, |left, right| {
            RelExpr::Minus(Box::new(left), Box::new(right))
        })
    }

    /// Set intersection.
    pub fn intersect(self, rhs: Self) -> Self {
        self.zip(rhs, |left, right| {
            RelExpr::Intersect(Box::new(left), Box::new(right))
        })
    }

    /// `{ cols }`.
    pub fn project<I, S>(self, cols: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.map(|input| {
            Ok(RelExpr::Project {
                input: Box::new(input),
                cols: ProjectList::Only(idents(cols)?),
            })
        })
    }

    /// `{ ALL BUT cols }`.
    pub fn all_but<I, S>(self, cols: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.map(|input| {
            Ok(RelExpr::Project {
                input: Box::new(input),
                cols: ProjectList::AllBut(idents(cols)?),
            })
        })
    }

    /// One `RENAME` pair. Another call is another node.
    pub fn rename(self, from: &str, to: &str) -> Self {
        self.map(|input| {
            Ok(RelExpr::Rename {
                input: Box::new(input),
                map: vec![(Ident::new(from)?, Ident::new(to)?)],
            })
        })
    }

    /// One `EXTEND` node with one item. Chain calls for sequential extend.
    pub fn extend(self, name: &str, expr: ScalarExpr) -> Self {
        self.map(|input| {
            Ok(RelExpr::Extend {
                input: Box::new(input),
                items: vec![(Ident::new(name)?, expr)],
            })
        })
    }

    /// One `EXTEND` node. Items are simultaneous and do not see each other.
    pub fn extend_all(self, items: &[(&str, ScalarExpr)]) -> Self {
        self.map(|input| {
            let mut names = BTreeSet::new();
            let mut built = Vec::with_capacity(items.len());
            for (name, expr) in items {
                let name = Ident::new(*name)?;
                if !names.insert(name.clone()) {
                    return Err(Error::type_error(format!("duplicate extension `{name}`")));
                }
                built.push((name, expr.clone()));
            }
            Ok(RelExpr::Extend {
                input: Box::new(input),
                items: built,
            })
        })
    }

    /// `TCLOSE`. The heading is unchanged. Bind checks the two attributes.
    pub fn tclose(self, from: &str, to: &str) -> Self {
        self.map(|input| {
            Ok(RelExpr::TClose {
                input: Box::new(input),
                from: Ident::new(from)?,
                to: Ident::new(to)?,
            })
        })
    }

    /// `SUMMARIZE`.
    pub fn summarize(self, by: &[&str], aggs: Vec<AggItem>) -> Self {
        self.map(|input| {
            Ok(RelExpr::Summarize {
                input: Box::new(input),
                by: idents(by.iter().copied())?,
                aggs,
            })
        })
    }

    /// `GROUP`.
    pub fn group(self, cols: &[&str], as_name: &str) -> Self {
        self.pack(cols, as_name, true)
    }

    /// `WRAP`.
    pub fn wrap(self, cols: &[&str], as_name: &str) -> Self {
        self.pack(cols, as_name, false)
    }

    fn pack(self, cols: &[&str], as_name: &str, group: bool) -> Self {
        self.map(|input| {
            let cols = idents(cols.iter().copied())?;
            let as_name = Ident::new(as_name)?;
            Ok(if group {
                RelExpr::Group {
                    input: Box::new(input),
                    cols,
                    as_name,
                }
            } else {
                RelExpr::Wrap {
                    input: Box::new(input),
                    cols,
                    as_name,
                }
            })
        })
    }

    /// `UNGROUP`.
    pub fn ungroup(self, attr: &str) -> Self {
        self.map(|input| {
            Ok(RelExpr::Ungroup {
                input: Box::new(input),
                attr: Ident::new(attr)?,
            })
        })
    }

    /// `UNWRAP`.
    pub fn unwrap(self, attr: &str) -> Self {
        self.map(|input| {
            Ok(RelExpr::Unwrap {
                input: Box::new(input),
                attr: Ident::new(attr)?,
            })
        })
    }

    /// `TOP from TO to BY { by }`. `as_name` adds the 1-based position.
    ///
    /// Duplicate names in `by`, and an `as_name` that is one of them, are type
    /// errors. Unknown names are left for bind.
    pub fn top(self, from: ScalarExpr, to: ScalarExpr, by: &[&str], as_name: Option<&str>) -> Self {
        self.map(|input| {
            let by = idents(by.iter().copied())?;
            let mut seen = BTreeSet::new();
            for name in &by {
                if !seen.insert(name.clone()) {
                    return Err(Error::type_error(format!("duplicate attribute `{name}`")));
                }
            }
            let ord = match as_name {
                Some(name) => Some(Ident::new(name)?),
                None => None,
            };
            if let Some(name) = &ord
                && by.iter().any(|item| item == name)
            {
                return Err(Error::type_error(format!(
                    "attribute `{name}` already exists"
                )));
            }
            Ok(RelExpr::Top {
                input: Box::new(input),
                from,
                to,
                by,
                ord,
            })
        })
    }

    /// `WITH name := self : body`.
    pub fn with(self, name: &str, body: Self) -> Self {
        Self {
            expr: (|| {
                let value = self.expr?;
                let body = body.expr?;
                Ok(RelExpr::Let {
                    name: Ident::new(name)?,
                    value: Box::new(value),
                    body: Box::new(body),
                })
            })(),
        }
    }

    /// The relation expression.
    pub fn finish(self) -> Result<RelExpr> {
        self.expr
    }
}

fn idents<I, S>(names: I) -> Result<Vec<Ident>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    names
        .into_iter()
        .map(|name| Ident::new(name.as_ref()))
        .collect()
}

/// `name := expr`, as a one-arm [`Statement::Writes`].
pub fn assign(target: &str, expr: RelExpr) -> Result<Statement> {
    Ok(Statement::Writes(vec![Write::Assign {
        target: Ident::new(target)?,
        expr,
    }]))
}

/// `INSERT`, as a one-arm [`Statement::Writes`].
pub fn insert(target: &str, expr: RelExpr) -> Result<Statement> {
    Ok(Statement::Writes(vec![Write::Insert {
        target: Ident::new(target)?,
        expr,
    }]))
}

/// `DELETE`, as a one-arm [`Statement::Writes`].
pub fn delete(target: &str, pred: Option<BoolExpr>) -> Result<Statement> {
    Ok(Statement::Writes(vec![Write::Delete {
        target: Ident::new(target)?,
        pred,
    }]))
}

/// `UPDATE`, as a one-arm [`Statement::Writes`].
pub fn update(
    target: &str,
    pred: Option<BoolExpr>,
    sets: &[(&str, ScalarExpr)],
) -> Result<Statement> {
    let mut built = Vec::with_capacity(sets.len());
    for (name, expr) in sets {
        built.push((Ident::new(*name)?, expr.clone()));
    }
    Ok(Statement::Writes(vec![Write::Update {
        target: Ident::new(target)?,
        pred,
        sets: built,
    }]))
}

/// Several simultaneous arms.
pub fn writes(arms: Vec<Write>) -> Statement {
    Statement::Writes(arms)
}

/// `TYPE name POSSREP`.
pub fn type_def(name: &str, rep: TypeRef, constraint: Option<BoolExpr>) -> Result<Statement> {
    Ok(Statement::TypeDef(TypeDef::Possrep {
        name: Ident::new(name)?,
        rep,
        constraint,
    }))
}

/// `TYPE name<params> UNION`.
pub fn union_type(
    name: &str,
    params: &[&str],
    variants: &[VariantDef],
    constraint: Option<BoolExpr>,
) -> Result<Statement> {
    if params.len() > MAX_TYPE_PARAMS {
        return Err(Error::type_error(format!(
            "a sum has {} type parameters; the maximum is {MAX_TYPE_PARAMS}",
            params.len()
        )));
    }
    let mut seen_params = BTreeSet::new();
    let mut built_params = Vec::with_capacity(params.len());
    for param in params {
        let param = Ident::new(*param)?;
        if !seen_params.insert(param.clone()) {
            return Err(Error::type_error(format!(
                "duplicate type parameter `{param}`"
            )));
        }
        built_params.push(param);
    }
    let mut seen_variants = BTreeSet::new();
    for variant in variants {
        if !seen_variants.insert(variant.name.clone()) {
            return Err(Error::type_error(format!(
                "duplicate variant `{}`",
                variant.name
            )));
        }
        let mut seen_fields = BTreeSet::new();
        for (field, _) in &variant.fields {
            if !seen_fields.insert(field.clone()) {
                return Err(Error::type_error(format!(
                    "duplicate field `{field}` on `{}`",
                    variant.name
                )));
            }
        }
    }
    if variants.is_empty() {
        return Err(Error::type_error("a sum needs a variant"));
    }
    Ok(Statement::TypeDef(TypeDef::Union {
        name: Ident::new(name)?,
        params: built_params,
        variants: variants.to_vec(),
        constraint,
    }))
}

/// `RELATION` with its keys.
pub fn relation_def(
    name: &str,
    attrs: &[(&str, TypeRef)],
    keys: &[Vec<&str>],
) -> Result<Statement> {
    if attrs.is_empty() {
        return Err(Error::type_error("a relation needs an attribute"));
    }
    if keys.is_empty() {
        return Err(Error::type_error("a relation needs a key"));
    }
    let mut names = BTreeSet::new();
    let mut built_attrs = Vec::with_capacity(attrs.len());
    for (attr, ty) in attrs {
        let attr = Ident::new(*attr)?;
        if !names.insert(attr.clone()) {
            return Err(Error::type_error(format!("duplicate attribute `{attr}`")));
        }
        check_type_depth(ty)?;
        built_attrs.push((attr, ty.clone()));
    }
    let mut built_keys = Vec::with_capacity(keys.len());
    for key in keys {
        if key.is_empty() {
            return Err(Error::type_error("a key needs an attribute"));
        }
        let mut key_names = BTreeSet::new();
        let mut built = Vec::with_capacity(key.len());
        for attr in key {
            let attr = Ident::new(*attr)?;
            if !names.contains(&attr) {
                return Err(Error::type_error(format!("unknown key attribute `{attr}`")));
            }
            if !key_names.insert(attr.clone()) {
                return Err(Error::type_error(format!(
                    "duplicate key attribute `{attr}`"
                )));
            }
            built.push(attr);
        }
        built_keys.push(built);
    }
    Ok(Statement::RelationDef(crate::ast::RelationDef {
        name: Ident::new(name)?,
        attrs: built_attrs,
        keys: built_keys,
    }))
}

/// `Name<args…>`, with no spaces when printed. Depth above 8 is [`LimitKind::Depth`].
pub fn type_app(name: &str, args: &[TypeRef]) -> Result<TypeRef> {
    if args.len() > MAX_TYPE_PARAMS {
        return Err(Error::type_error(format!(
            "type application has {} arguments; the maximum is {MAX_TYPE_PARAMS}",
            args.len()
        )));
    }
    let ty = TypeRef::app(Ident::new(name)?, args.to_vec());
    check_type_depth(&ty)?;
    Ok(ty)
}

/// `Type::Variant` or `Type<Args>::Variant`.
pub fn construct(ty: TypeRef, variant: &str, fields: &[(&str, ScalarExpr)]) -> Result<ScalarExpr> {
    let TypeRef::Named { name, args } = ty else {
        return Err(Error::type_error("a constructor type must be a named type"));
    };
    check_type_depth(&TypeRef::Named {
        name: name.clone(),
        args: args.clone(),
    })?;
    let mut seen = BTreeSet::new();
    let mut built = Vec::with_capacity(fields.len());
    for (field, expr) in fields {
        let field = Ident::new(*field)?;
        if !seen.insert(field.clone()) {
            return Err(Error::type_error(format!("duplicate field `{field}`")));
        }
        built.push((field, expr.clone()));
    }
    Ok(ScalarExpr::Construct {
        ty: name,
        args,
        variant: Ident::new(variant)?,
        fields: built,
    })
}

/// Scalar `CASE`.
pub fn case_expr(scrutinee: ScalarExpr, arms: Vec<CaseArm>) -> ScalarExpr {
    ScalarExpr::Case {
        scrutinee: Box::new(scrutinee),
        arms,
    }
}

/// `scrutinee IS Type::Variant`.
pub fn is_variant(scrutinee: ScalarExpr, ty: TypeRef, variant: &str) -> Result<BoolExpr> {
    let TypeRef::Named { name, args } = ty else {
        return Err(Error::type_error("IS needs a named type"));
    };
    check_type_depth(&TypeRef::Named {
        name: name.clone(),
        args: args.clone(),
    })?;
    Ok(BoolExpr::Is {
        scrutinee,
        ty: name,
        args,
        variant: Ident::new(variant)?,
    })
}

/// Bare attribute.
pub fn attr(name: &str) -> Result<ScalarExpr> {
    Ok(ScalarExpr::Attr {
        qualifier: None,
        name: Ident::new(name)?,
    })
}

/// Integer literal.
pub fn lit_int(v: i64) -> ScalarExpr {
    ScalarExpr::Lit(crate::ast::Literal::Int(v))
}

/// Text literal.
pub fn lit_text(v: &str) -> ScalarExpr {
    ScalarExpr::Lit(crate::ast::Literal::Text(v.to_owned()))
}

/// `$n`, one-based. `param(1)` is `$1`. `param(0)` is a type error.
pub fn param(n: u32) -> Result<ScalarExpr> {
    let Some(index) = n.checked_sub(1) else {
        return Err(Error::type_error("$0 is not a parameter"));
    };
    Ok(ScalarExpr::ParamPos(index))
}

/// `||`.
pub fn concat(left: ScalarExpr, right: ScalarExpr) -> ScalarExpr {
    ScalarExpr::Binary {
        op: BinOp::Concat,
        left: Box::new(left),
        right: Box::new(right),
    }
}

impl ScalarExpr {
    /// `>=`.
    pub fn ge(self, rhs: Self) -> BoolExpr {
        BoolExpr::Cmp(self, CmpOp::Ge, rhs)
    }

    /// `=`.
    pub fn eq(self, rhs: Self) -> BoolExpr {
        BoolExpr::Cmp(self, CmpOp::Eq, rhs)
    }
}

fn check_type_depth(ty: &TypeRef) -> Result<()> {
    let depth = app_depth(ty);
    if depth > MAX_TYPE_APP_DEPTH {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::Depth),
            format!("type application is nested {depth} deep; the maximum is {MAX_TYPE_APP_DEPTH}"),
        ));
    }
    Ok(())
}

fn app_depth(ty: &TypeRef) -> u32 {
    match ty {
        TypeRef::Named { args, .. } if args.is_empty() => 0,
        TypeRef::Named { args, .. } => 1 + args.iter().map(app_depth).max().unwrap_or(0),
        TypeRef::Relation(heading) | TypeRef::Tuple(heading) => heading
            .attrs()
            .iter()
            .map(|attr| app_depth(&attr.ty))
            .max()
            .unwrap_or(0),
        TypeRef::Dec { .. } => 0,
    }
}

/// Relations the checked builder can see. The catalog fills this later.
#[derive(Clone, Debug, Default)]
pub struct CatalogSnapshot {
    rels: BTreeMap<Ident, Heading>,
}

impl CatalogSnapshot {
    /// No relations.
    pub fn new() -> Self {
        Self {
            rels: BTreeMap::new(),
        }
    }

    /// Add a base relation.
    pub fn insert(&mut self, name: &str, heading: Heading) -> Result<()> {
        let name = Ident::new(name)?;
        if self.rels.contains_key(&name) {
            return Err(Error::type_error(format!("duplicate relation `{name}`")));
        }
        self.rels.insert(name, heading);
        Ok(())
    }

    /// A base relation, with its heading.
    pub fn rel(&self, name: &str) -> Result<CheckedRel<'_>> {
        let name = Ident::new(name)?;
        let heading = self
            .rels
            .get(&name)
            .cloned()
            .ok_or_else(|| Error::type_error(format!("unknown relation `{name}`")))?;
        Ok(CheckedRel {
            snapshot: self,
            expr: RelExpr::Var(name),
            heading,
        })
    }

    /// `TABLE_DEE`.
    pub fn dee(&self) -> CheckedRel<'_> {
        CheckedRel {
            snapshot: self,
            expr: RelExpr::Dee,
            heading: Heading::empty(),
        }
    }

    /// `TABLE_DUM`.
    pub fn dum(&self) -> CheckedRel<'_> {
        CheckedRel {
            snapshot: self,
            expr: RelExpr::Dum,
            heading: Heading::empty(),
        }
    }
}

/// A relation expression whose heading is known.
#[derive(Clone, Debug)]
pub struct CheckedRel<'a> {
    snapshot: &'a CatalogSnapshot,
    expr: RelExpr,
    heading: Heading,
}

/// A scalar whose type and scope heading are known.
#[derive(Clone, Debug)]
pub struct CheckedScalar<'a> {
    snapshot: &'a CatalogSnapshot,
    heading: Heading,
    expr: ScalarExpr,
    ty: TypeRef,
}

/// A boolean in a known scope.
#[derive(Clone, Debug)]
pub struct CheckedBool<'a> {
    snapshot: &'a CatalogSnapshot,
    heading: Heading,
    expr: BoolExpr,
}

impl<'a> CheckedRel<'a> {
    /// Heading, in derived ordinal order.
    pub fn heading(&self) -> &Heading {
        &self.heading
    }

    /// The unchecked tree.
    pub fn into_expr(self) -> RelExpr {
        self.expr
    }

    /// Attribute of this heading.
    pub fn attr(&self, name: &str) -> Result<CheckedScalar<'a>> {
        let name = Ident::new(name)?;
        let attr = self
            .heading
            .get(&name)
            .ok_or_else(|| Error::type_error(format!("unknown attribute `{name}`")))?;
        Ok(CheckedScalar {
            snapshot: self.snapshot,
            heading: self.heading.clone(),
            expr: ScalarExpr::Attr {
                qualifier: None,
                name,
            },
            ty: attr.ty.clone(),
        })
    }

    /// Integer literal in this scope.
    pub fn lit_int(&self, value: i64) -> CheckedScalar<'a> {
        CheckedScalar {
            snapshot: self.snapshot,
            heading: self.heading.clone(),
            expr: lit_int(value),
            ty: builtin("Int"),
        }
    }

    /// Text literal in this scope.
    pub fn lit_text(&self, value: &str) -> CheckedScalar<'a> {
        CheckedScalar {
            snapshot: self.snapshot,
            heading: self.heading.clone(),
            expr: lit_text(value),
            ty: builtin("Text"),
        }
    }

    /// `WHERE`.
    pub fn restrict(self, pred: CheckedBool<'a>) -> Result<Self> {
        self.same_scope(pred.snapshot, &pred.heading)?;
        Ok(Self {
            expr: RelExpr::Restrict {
                input: Box::new(self.expr),
                pred: Box::new(pred.expr),
            },
            ..self
        })
    }

    /// Natural join. Shared names must have one type. The left ordinals come first.
    pub fn join(self, rhs: Self) -> Result<Self> {
        self.combine(rhs, RelKind::Join)
    }

    /// Cartesian product. A shared name is a type error.
    pub fn times(self, rhs: Self) -> Result<Self> {
        self.combine(rhs, RelKind::Times)
    }

    /// Semijoin. The result heading is the left heading.
    pub fn matching(self, rhs: Self) -> Result<Self> {
        self.combine(rhs, RelKind::Matching)
    }

    /// Antijoin. The result heading is the left heading.
    pub fn not_matching(self, rhs: Self) -> Result<Self> {
        self.combine(rhs, RelKind::NotMatching)
    }

    /// Headings must be equal. The result keeps the left ordinals.
    pub fn union(self, rhs: Self) -> Result<Self> {
        self.combine(rhs, RelKind::Union)
    }

    /// Headings must be equal. The result keeps the left ordinals.
    pub fn minus(self, rhs: Self) -> Result<Self> {
        self.combine(rhs, RelKind::Minus)
    }

    /// Headings must be equal. The result keeps the left ordinals.
    pub fn intersect(self, rhs: Self) -> Result<Self> {
        self.combine(rhs, RelKind::Intersect)
    }

    fn combine(self, rhs: Self, kind: RelKind) -> Result<Self> {
        self.same_snapshot(rhs.snapshot)?;
        let heading = combine_headings(&self.heading, &rhs.heading, kind)?;
        let expr = match kind {
            RelKind::Join => RelExpr::Join(Box::new(self.expr), Box::new(rhs.expr)),
            RelKind::Times => RelExpr::Times(Box::new(self.expr), Box::new(rhs.expr)),
            RelKind::Matching => RelExpr::Matching(Box::new(self.expr), Box::new(rhs.expr)),
            RelKind::NotMatching => RelExpr::NotMatching(Box::new(self.expr), Box::new(rhs.expr)),
            RelKind::Union => RelExpr::Union(Box::new(self.expr), Box::new(rhs.expr)),
            RelKind::Minus => RelExpr::Minus(Box::new(self.expr), Box::new(rhs.expr)),
            RelKind::Intersect => RelExpr::Intersect(Box::new(self.expr), Box::new(rhs.expr)),
        };
        Ok(Self {
            snapshot: self.snapshot,
            expr,
            heading,
        })
    }

    /// `{ cols }`, in list order.
    pub fn project(self, cols: &[&str]) -> Result<Self> {
        let cols = idents(cols.iter().copied())?;
        let heading = project_only(&self.heading, &cols)?;
        Ok(Self {
            expr: RelExpr::Project {
                input: Box::new(self.expr),
                cols: ProjectList::Only(cols),
            },
            heading,
            ..self
        })
    }

    /// `{ ALL BUT cols }`, in input order.
    pub fn all_but(self, cols: &[&str]) -> Result<Self> {
        let cols = idents(cols.iter().copied())?;
        let heading = project_all_but(&self.heading, &cols)?;
        Ok(Self {
            expr: RelExpr::Project {
                input: Box::new(self.expr),
                cols: ProjectList::AllBut(cols),
            },
            heading,
            ..self
        })
    }

    /// One simultaneous rename pair.
    pub fn rename(self, from: &str, to: &str) -> Result<Self> {
        let map = vec![(Ident::new(from)?, Ident::new(to)?)];
        let heading = renamed(&self.heading, &map)?;
        Ok(Self {
            expr: RelExpr::Rename {
                input: Box::new(self.expr),
                map,
            },
            heading,
            ..self
        })
    }

    /// One extension. The new name is visible to a later `extend`.
    pub fn extend(self, name: &str, expr: CheckedScalar<'a>) -> Result<Self> {
        self.extend_items(&[(name, expr)])
    }

    /// Simultaneous extensions. A right-hand side that names a sibling is a type error.
    pub fn extend_all(self, items: &[(&str, CheckedScalar<'a>)]) -> Result<Self> {
        self.extend_items(items)
    }

    fn extend_items(self, items: &[(&str, CheckedScalar<'a>)]) -> Result<Self> {
        let mut new_names = BTreeSet::new();
        let mut parsed = Vec::with_capacity(items.len());
        for (name, expr) in items {
            self.same_scope(expr.snapshot, &expr.heading)?;
            let name = Ident::new(*name)?;
            if !new_names.insert(name.clone()) || self.heading.get(&name).is_some() {
                return Err(Error::type_error(format!("duplicate extension `{name}`")));
            }
            parsed.push((name, expr.expr.clone(), expr.ty.clone()));
        }
        let new_names: BTreeSet<Ident> = parsed.iter().map(|(name, _, _)| name.clone()).collect();
        for (name, expr, _) in &parsed {
            if scalar_refs(expr, &new_names) {
                return Err(Error::type_error(format!(
                    "`{name}` cannot see a sibling extension"
                )));
            }
        }
        let mut attrs = self
            .heading
            .attrs()
            .iter()
            .map(|attr| (attr.name.clone(), attr.ty.clone()))
            .collect::<Vec<_>>();
        for (name, _, ty) in &parsed {
            attrs.push((name.clone(), ty.clone()));
        }
        let heading = Heading::try_new(attrs)?;
        Ok(Self {
            expr: RelExpr::Extend {
                input: Box::new(self.expr),
                items: parsed
                    .into_iter()
                    .map(|(name, expr, _)| (name, expr))
                    .collect(),
            },
            heading,
            ..self
        })
    }

    /// `TCLOSE`. The heading stays. Both names exist, differ, and share a type.
    pub fn tclose(self, from: &str, to: &str) -> Result<Self> {
        if self.heading.len() != 2 {
            return Err(Error::type_error("TCLOSE needs exactly two attributes"));
        }
        let from = Ident::new(from)?;
        let to = Ident::new(to)?;
        if from == to {
            return Err(Error::type_error("TCLOSE attributes must differ"));
        }
        let from_attr = self.heading.get(&from).ok_or_else(|| {
            Error::type_error(format!("TCLOSE attribute `{from}` is not in the heading"))
        })?;
        let to_attr = self.heading.get(&to).ok_or_else(|| {
            Error::type_error(format!("TCLOSE attribute `{to}` is not in the heading"))
        })?;
        if from_attr.ty != to_attr.ty {
            return Err(Error::type_error("TCLOSE attributes have different types"));
        }
        Ok(Self {
            expr: RelExpr::TClose {
                input: Box::new(self.expr),
                from,
                to,
            },
            ..self
        })
    }

    /// `SUMMARIZE`. An empty `by` is the grand aggregate.
    pub fn summarize(self, by: &[&str], aggs: Vec<AggItem>) -> Result<Self> {
        let by = idents(by.iter().copied())?;
        let mut attrs = Vec::new();
        let mut seen = BTreeSet::new();
        for name in &by {
            let attr = self
                .heading
                .get(name)
                .ok_or_else(|| Error::type_error(format!("unknown attribute `{name}`")))?;
            if !seen.insert(name.clone()) {
                return Err(Error::type_error(format!(
                    "duplicate summary attribute `{name}`"
                )));
            }
            attrs.push((name.clone(), attr.ty.clone()));
        }
        for agg in &aggs {
            if !seen.insert(agg.name.clone()) {
                return Err(Error::type_error(format!(
                    "duplicate summary attribute `{}`",
                    agg.name
                )));
            }
            attrs.push((agg.name.clone(), agg_type(&self.heading, agg)?));
        }
        let heading = Heading::try_new(attrs)?;
        Ok(Self {
            expr: RelExpr::Summarize {
                input: Box::new(self.expr),
                by,
                aggs,
            },
            heading,
            ..self
        })
    }

    /// `GROUP`. Grouping attributes stay in input order. The RVA uses the list order.
    pub fn group(self, cols: &[&str], as_name: &str) -> Result<Self> {
        self.pack_checked(cols, as_name, true)
    }

    /// `WRAP`.
    pub fn wrap(self, cols: &[&str], as_name: &str) -> Result<Self> {
        self.pack_checked(cols, as_name, false)
    }

    fn pack_checked(self, cols: &[&str], as_name: &str, group: bool) -> Result<Self> {
        let cols = idents(cols.iter().copied())?;
        let as_name = Ident::new(as_name)?;
        let mut packed = Vec::with_capacity(cols.len());
        let mut packed_names = BTreeSet::new();
        for name in &cols {
            let attr = self
                .heading
                .get(name)
                .ok_or_else(|| Error::type_error(format!("unknown attribute `{name}`")))?;
            if !packed_names.insert(name.clone()) {
                return Err(Error::type_error(format!("duplicate attribute `{name}`")));
            }
            packed.push((name.clone(), attr.ty.clone()));
        }
        let nested = Heading::try_new(packed)?;
        let nested_ty = if group {
            TypeRef::Relation(nested)
        } else {
            TypeRef::Tuple(nested)
        };
        let mut attrs = Vec::new();
        for attr in self.heading.attrs() {
            if !packed_names.contains(&attr.name) {
                attrs.push((attr.name.clone(), attr.ty.clone()));
            }
        }
        if attrs.iter().any(|(name, _)| name == &as_name) {
            return Err(Error::type_error(format!(
                "duplicate attribute `{as_name}`"
            )));
        }
        attrs.push((as_name.clone(), nested_ty));
        let heading = Heading::try_new(attrs)?;
        let expr = if group {
            RelExpr::Group {
                input: Box::new(self.expr),
                cols,
                as_name,
            }
        } else {
            RelExpr::Wrap {
                input: Box::new(self.expr),
                cols,
                as_name,
            }
        };
        Ok(Self {
            expr,
            heading,
            ..self
        })
    }

    /// `UNGROUP`. An empty nested relation drops the outer tuple at execution, not here.
    pub fn ungroup(self, attr: &str) -> Result<Self> {
        self.unpack(attr, true)
    }

    /// `UNWRAP`.
    pub fn unwrap(self, attr: &str) -> Result<Self> {
        self.unpack(attr, false)
    }

    /// `TOP from TO to BY { by }`. `as_name` appends an `INT` position.
    ///
    /// The `BY` list has to name known attributes. Key coverage is checked by bind.
    pub fn top(
        self,
        from: ScalarExpr,
        to: ScalarExpr,
        by: &[&str],
        as_name: Option<&str>,
    ) -> Result<Self> {
        let by = idents(by.iter().copied())?;
        let mut seen = BTreeSet::new();
        for name in &by {
            if self.heading.get(name).is_none() {
                return Err(Error::type_error(format!("unknown attribute `{name}`")));
            }
            if !seen.insert(name.clone()) {
                return Err(Error::type_error(format!("duplicate attribute `{name}`")));
            }
        }
        let ord = match as_name {
            Some(name) => {
                let name = Ident::new(name)?;
                if self.heading.get(&name).is_some() {
                    return Err(Error::type_error(format!(
                        "attribute `{name}` already exists"
                    )));
                }
                Some(name)
            }
            None => None,
        };
        let mut attrs = Vec::new();
        for attr in self.heading.attrs() {
            attrs.push((attr.name.clone(), attr.ty.clone()));
        }
        if let Some(name) = &ord {
            attrs.push((name.clone(), TypeRef::named(Ident::builtin("Int"))));
        }
        let heading = Heading::try_new(attrs)?;
        Ok(Self {
            expr: RelExpr::Top {
                input: Box::new(self.expr),
                from,
                to,
                by,
                ord,
            },
            heading,
            ..self
        })
    }

    fn unpack(self, attr: &str, group: bool) -> Result<Self> {
        let attr = Ident::new(attr)?;
        let found = self
            .heading
            .get(&attr)
            .ok_or_else(|| Error::type_error(format!("unknown attribute `{attr}`")))?;
        let nested = match &found.ty {
            TypeRef::Relation(heading) if group => heading,
            TypeRef::Tuple(heading) if !group => heading,
            _ => {
                return Err(Error::type_error(format!(
                    "`{attr}` is not a {} value",
                    if group { "relation" } else { "tuple" }
                )));
            }
        };
        for inner in nested.attrs() {
            if self.heading.get(&inner.name).is_some() {
                return Err(Error::type_error(format!(
                    "ungrouped attribute `{}` collides with an outer name",
                    inner.name
                )));
            }
        }
        let mut attrs = Vec::new();
        for outer in self.heading.attrs() {
            if outer.name == attr {
                for inner in nested.attrs() {
                    attrs.push((inner.name.clone(), inner.ty.clone()));
                }
            } else {
                attrs.push((outer.name.clone(), outer.ty.clone()));
            }
        }
        let heading = Heading::try_new(attrs)?;
        let expr = if group {
            RelExpr::Ungroup {
                input: Box::new(self.expr),
                attr,
            }
        } else {
            RelExpr::Unwrap {
                input: Box::new(self.expr),
                attr,
            }
        };
        Ok(Self {
            expr,
            heading,
            ..self
        })
    }

    /// `WITH name := self : body`. The result heading is the body's.
    pub fn with(self, name: &str, body: Self) -> Result<Self> {
        self.same_snapshot(body.snapshot)?;
        Ok(Self {
            snapshot: self.snapshot,
            expr: RelExpr::Let {
                name: Ident::new(name)?,
                value: Box::new(self.expr),
                body: Box::new(body.expr),
            },
            heading: body.heading,
        })
    }

    fn same_snapshot(&self, other: &CatalogSnapshot) -> Result<()> {
        if std::ptr::eq(self.snapshot, other) {
            Ok(())
        } else {
            Err(Error::type_error(
                "checked expressions are from different catalogs",
            ))
        }
    }

    fn same_scope(&self, snapshot: &CatalogSnapshot, heading: &Heading) -> Result<()> {
        self.same_snapshot(snapshot)?;
        if &self.heading != heading {
            return Err(Error::type_error(
                "expression is not in this relation's scope",
            ));
        }
        Ok(())
    }
}

impl<'a> CheckedScalar<'a> {
    /// The scalar tree.
    pub fn into_expr(self) -> ScalarExpr {
        self.expr
    }

    /// `>=`. Both sides must have the same type and scope.
    pub fn ge(self, rhs: Self) -> Result<CheckedBool<'a>> {
        self.cmp(rhs, CmpOp::Ge)
    }

    /// `=`.
    pub fn eq(self, rhs: Self) -> Result<CheckedBool<'a>> {
        self.cmp(rhs, CmpOp::Eq)
    }

    fn cmp(self, rhs: Self, op: CmpOp) -> Result<CheckedBool<'a>> {
        if !std::ptr::eq(self.snapshot, rhs.snapshot) || self.heading != rhs.heading {
            return Err(Error::type_error("comparison mixes scopes"));
        }
        if self.ty != rhs.ty {
            return Err(Error::type_error("comparison mixes types"));
        }
        Ok(CheckedBool {
            snapshot: self.snapshot,
            heading: self.heading,
            expr: BoolExpr::Cmp(self.expr, op, rhs.expr),
        })
    }
}

#[derive(Clone, Copy)]
enum RelKind {
    Join,
    Times,
    Matching,
    NotMatching,
    Union,
    Minus,
    Intersect,
}

fn combine_headings(left: &Heading, right: &Heading, kind: RelKind) -> Result<Heading> {
    match kind {
        RelKind::Union | RelKind::Minus | RelKind::Intersect => {
            if left != right {
                return Err(Error::type_error("set operands have different headings"));
            }
            Ok(left.clone())
        }
        RelKind::Times => {
            if left
                .attrs()
                .iter()
                .any(|attr| right.get(&attr.name).is_some())
            {
                return Err(Error::type_error("TIMES shares an attribute name"));
            }
            concat_headings(left, right, false)
        }
        RelKind::Join => {
            for attr in left.attrs() {
                if let Some(other) = right.get(&attr.name)
                    && other.ty != attr.ty
                {
                    return Err(Error::type_error(format!(
                        "join attribute `{}` has two types",
                        attr.name
                    )));
                }
            }
            concat_headings(left, right, true)
        }
        RelKind::Matching | RelKind::NotMatching => {
            for attr in left.attrs() {
                if let Some(other) = right.get(&attr.name)
                    && other.ty != attr.ty
                {
                    return Err(Error::type_error(format!(
                        "join attribute `{}` has two types",
                        attr.name
                    )));
                }
            }
            Ok(left.clone())
        }
    }
}

fn concat_headings(left: &Heading, right: &Heading, skip_shared: bool) -> Result<Heading> {
    let mut attrs = left
        .attrs()
        .iter()
        .map(|attr| (attr.name.clone(), attr.ty.clone()))
        .collect::<Vec<_>>();
    for attr in right.attrs() {
        if skip_shared && left.get(&attr.name).is_some() {
            continue;
        }
        attrs.push((attr.name.clone(), attr.ty.clone()));
    }
    Heading::try_new(attrs)
}

fn project_only(heading: &Heading, cols: &[Ident]) -> Result<Heading> {
    let mut seen = BTreeSet::new();
    let mut attrs = Vec::with_capacity(cols.len());
    for name in cols {
        let attr = heading
            .get(name)
            .ok_or_else(|| Error::type_error(format!("unknown attribute `{name}`")))?;
        if !seen.insert(name.clone()) {
            return Err(Error::type_error(format!("duplicate attribute `{name}`")));
        }
        attrs.push((name.clone(), attr.ty.clone()));
    }
    Heading::try_new(attrs)
}

fn project_all_but(heading: &Heading, cols: &[Ident]) -> Result<Heading> {
    let mut dropped = BTreeSet::new();
    for name in cols {
        if heading.get(name).is_none() {
            return Err(Error::type_error(format!("unknown attribute `{name}`")));
        }
        if !dropped.insert(name.clone()) {
            return Err(Error::type_error(format!("duplicate attribute `{name}`")));
        }
    }
    Heading::try_new(
        heading
            .attrs()
            .iter()
            .filter(|attr| !dropped.contains(&attr.name))
            .map(|attr| (attr.name.clone(), attr.ty.clone()))
            .collect(),
    )
}

fn renamed(heading: &Heading, map: &[(Ident, Ident)]) -> Result<Heading> {
    let mut froms = BTreeMap::new();
    for (from, to) in map {
        if heading.get(from).is_none() {
            return Err(Error::type_error(format!("unknown attribute `{from}`")));
        }
        if froms.insert(from.clone(), to.clone()).is_some() {
            return Err(Error::type_error(format!("duplicate rename of `{from}`")));
        }
    }
    Heading::try_new(
        heading
            .attrs()
            .iter()
            .map(|attr| {
                let name = froms
                    .get(&attr.name)
                    .cloned()
                    .unwrap_or_else(|| attr.name.clone());
                (name, attr.ty.clone())
            })
            .collect(),
    )
}

fn agg_type(heading: &Heading, agg: &AggItem) -> Result<TypeRef> {
    match agg.func {
        AggFunc::Count => {
            if agg.arg.is_some() {
                return Err(Error::type_error("COUNT takes no argument"));
            }
            Ok(builtin("Int"))
        }
        AggFunc::Sum | AggFunc::Min | AggFunc::Max => {
            let ty = infer_scalar(
                heading,
                agg.arg
                    .as_ref()
                    .ok_or_else(|| Error::type_error("aggregate needs an argument"))?,
            )?;
            if !is_numeric(&ty) {
                return Err(Error::type_error("SUM, MIN, and MAX need Int or Dec"));
            }
            Ok(ty)
        }
        AggFunc::And | AggFunc::Or => {
            let ty = infer_scalar(
                heading,
                agg.arg
                    .as_ref()
                    .ok_or_else(|| Error::type_error("aggregate needs an argument"))?,
            )?;
            if ty != builtin("Bool") {
                return Err(Error::type_error("AND and OR need Bool"));
            }
            Ok(ty)
        }
    }
}

fn is_numeric(ty: &TypeRef) -> bool {
    match ty {
        TypeRef::Dec { .. } => true,
        TypeRef::Named { name, args } if args.is_empty() && name.as_str() == "Int" => true,
        _ => false,
    }
}

fn infer_scalar(heading: &Heading, expr: &ScalarExpr) -> Result<TypeRef> {
    match expr {
        ScalarExpr::Attr {
            qualifier: Some(_), ..
        } => Err(Error::new(
            ErrorKind::Unsupported("qualified attribute"),
            "a qualified attribute is not supported; use MATCHING",
        )),
        ScalarExpr::Attr {
            qualifier: None,
            name,
        } => heading
            .get(name)
            .map(|attr| attr.ty.clone())
            .ok_or_else(|| Error::type_error(format!("unknown attribute `{name}`"))),
        ScalarExpr::Lit(crate::ast::Literal::Bool(_)) => Ok(builtin("Bool")),
        ScalarExpr::Lit(crate::ast::Literal::Int(_)) => Ok(builtin("Int")),
        ScalarExpr::Lit(crate::ast::Literal::Text(_)) => Ok(builtin("Text")),
        ScalarExpr::Lit(crate::ast::Literal::Bytes(_)) => Ok(builtin("Bytes")),
        ScalarExpr::Lit(crate::ast::Literal::Dec {
            precision, scale, ..
        }) => TypeRef::dec(*precision, *scale),
        ScalarExpr::ParamPos(_) | ScalarExpr::ParamNamed(_) => {
            Err(Error::type_error("ambiguous parameter; cast it"))
        }
        ScalarExpr::Selector { ty, arg } => {
            let _ = infer_scalar(heading, arg)?;
            Ok(TypeRef::named(ty.clone()))
        }
        ScalarExpr::The(_) => Err(Error::type_error(
            "the builder does not check THE; prepare does",
        )),
        ScalarExpr::Cast { expr, ty } => {
            let _ = infer_scalar(heading, expr)?;
            check_type_depth(ty)?;
            Ok(ty.clone())
        }
        ScalarExpr::Unary { expr, .. } => {
            let ty = infer_scalar(heading, expr)?;
            if !is_numeric(&ty) {
                return Err(Error::type_error("unary minus needs Int or Dec"));
            }
            Ok(ty)
        }
        ScalarExpr::Binary { op, left, right } => {
            let left_ty = infer_scalar(heading, left)?;
            let right_ty = infer_scalar(heading, right)?;
            match op {
                BinOp::Concat => {
                    if left_ty == builtin("Text") && right_ty == builtin("Text") {
                        Ok(builtin("Text"))
                    } else {
                        Err(Error::type_error("|| needs Text"))
                    }
                }
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                    if left_ty == right_ty && is_numeric(&left_ty) {
                        Ok(left_ty)
                    } else {
                        Err(Error::type_error(
                            "arithmetic needs two Ints or two Decs of the same precision and scale",
                        ))
                    }
                }
            }
        }
        ScalarExpr::If { cond, then_, else_ } => {
            check_bool_closed(heading, cond)?;
            let then_ty = infer_scalar(heading, then_)?;
            let else_ty = infer_scalar(heading, else_)?;
            if then_ty != else_ty {
                return Err(Error::type_error("IF branches have different types"));
            }
            Ok(then_ty)
        }
        ScalarExpr::Construct {
            ty, args, fields, ..
        } => {
            for (_, field) in fields {
                let _ = infer_scalar(heading, field)?;
            }
            let ty = TypeRef::Named {
                name: ty.clone(),
                args: args.clone(),
            };
            check_type_depth(&ty)?;
            Ok(ty)
        }
        ScalarExpr::Case { arms, .. } => {
            let mut result = None;
            for arm in arms {
                if pattern_binds(&arm.pattern) {
                    return Err(Error::type_error(
                        "the builder does not check CASE binders; prepare does",
                    ));
                }
                if let Some(guard) = &arm.guard {
                    check_bool_closed(heading, guard)?;
                }
                let CaseBodyRef::Scalar(body) = case_body(arm) else {
                    return Err(Error::type_error("a scalar CASE has a boolean arm"));
                };
                let ty = infer_scalar(heading, body)?;
                if let Some(previous) = &result {
                    if previous != &ty {
                        return Err(Error::type_error("CASE arms have different types"));
                    }
                } else {
                    result = Some(ty);
                }
            }
            result.ok_or_else(|| Error::type_error("CASE needs an arm"))
        }
        ScalarExpr::Tuple(fields) => {
            if fields.is_empty() {
                return Ok(TypeRef::Tuple(Heading::empty()));
            }
            let mut seen = BTreeSet::new();
            let mut attrs = Vec::with_capacity(fields.len());
            for (name, expr) in fields {
                if !seen.insert(name.clone()) {
                    return Err(Error::type_error(format!("duplicate attribute `{name}`")));
                }
                attrs.push((name.clone(), infer_scalar(heading, expr)?));
            }
            Ok(TypeRef::Tuple(Heading::try_new(attrs)?))
        }
        ScalarExpr::Rel(_) => Err(Error::type_error(
            "the builder does not check a relation inside a scalar; prepare does",
        )),
        ScalarExpr::Apply { .. } => Err(Error::type_error("operator calls are checked at prepare")),
    }
}

enum CaseBodyRef<'a> {
    Scalar(&'a ScalarExpr),
    Bool(&'a BoolExpr),
}

fn case_body(arm: &CaseArm) -> CaseBodyRef<'_> {
    match &arm.body {
        crate::ast::CaseBody::Scalar(expr) => CaseBodyRef::Scalar(expr),
        crate::ast::CaseBody::Bool(expr) => CaseBodyRef::Bool(expr),
    }
}

fn pattern_binds(pat: &Pattern) -> bool {
    match pat {
        Pattern::Wild => false,
        Pattern::Bind(_) => true,
        Pattern::Variant { fields, .. } | Pattern::Tuple(fields) => {
            fields.iter().any(|field| match &field.pat {
                None => true,
                Some(pat) => pattern_binds(pat),
            })
        }
    }
}

fn check_bool_closed(heading: &Heading, expr: &BoolExpr) -> Result<()> {
    match expr {
        BoolExpr::Lit(_) => Ok(()),
        BoolExpr::Not(inner) => check_bool_closed(heading, inner),
        BoolExpr::And(left, right) | BoolExpr::Or(left, right) => {
            check_bool_closed(heading, left)?;
            check_bool_closed(heading, right)
        }
        BoolExpr::Cmp(left, _, right) => {
            let left_ty = infer_scalar(heading, left)?;
            let right_ty = infer_scalar(heading, right)?;
            if left_ty != right_ty {
                return Err(Error::type_error("comparison mixes types"));
            }
            Ok(())
        }
        BoolExpr::RelCmp(_, _, _) | BoolExpr::Exists(_) => Err(Error::type_error(
            "the builder does not check a relation inside a scalar; prepare does",
        )),
        BoolExpr::StartsWith(left, right) => {
            let left_ty = infer_scalar(heading, left)?;
            let right_ty = infer_scalar(heading, right)?;
            let text = builtin("Text");
            let bytes = builtin("Bytes");
            if !((left_ty == text && right_ty == text) || (left_ty == bytes && right_ty == bytes)) {
                return Err(Error::type_error("STARTS_WITH expects Text or Bytes"));
            }
            Ok(())
        }
        BoolExpr::Is { scrutinee, .. } => {
            let _ = infer_scalar(heading, scrutinee)?;
            Ok(())
        }
        BoolExpr::Case { arms, .. } => {
            for arm in arms {
                if pattern_binds(&arm.pattern) {
                    return Err(Error::type_error(
                        "the builder does not check CASE binders; prepare does",
                    ));
                }
                if let Some(guard) = &arm.guard {
                    check_bool_closed(heading, guard)?;
                }
                let CaseBodyRef::Bool(body) = case_body(arm) else {
                    return Err(Error::type_error("a boolean CASE has a scalar arm"));
                };
                check_bool_closed(heading, body)?;
            }
            if arms.is_empty() {
                return Err(Error::type_error("CASE needs an arm"));
            }
            Ok(())
        }
        BoolExpr::Value(scalar) => {
            let _ = infer_scalar(heading, scalar)?;
            Ok(())
        }
    }
}

fn scalar_refs(expr: &ScalarExpr, names: &BTreeSet<Ident>) -> bool {
    match expr {
        ScalarExpr::Attr { name, .. } => names.contains(name),
        ScalarExpr::Lit(_) | ScalarExpr::ParamPos(_) | ScalarExpr::ParamNamed(_) => false,
        ScalarExpr::Selector { arg, .. }
        | ScalarExpr::The(arg)
        | ScalarExpr::Unary { expr: arg, .. } => scalar_refs(arg, names),
        ScalarExpr::Cast { expr, .. } => scalar_refs(expr, names),
        ScalarExpr::Binary { left, right, .. } => {
            scalar_refs(left, names) || scalar_refs(right, names)
        }
        ScalarExpr::If { cond, then_, else_ } => {
            bool_refs(cond, names) || scalar_refs(then_, names) || scalar_refs(else_, names)
        }
        ScalarExpr::Construct { fields, .. } => {
            fields.iter().any(|(_, expr)| scalar_refs(expr, names))
        }
        ScalarExpr::Case { scrutinee, arms } => {
            scalar_refs(scrutinee, names)
                || arms.iter().any(|arm| {
                    arm.guard
                        .as_ref()
                        .is_some_and(|guard| bool_refs(guard, names))
                        || match &arm.body {
                            crate::ast::CaseBody::Scalar(expr) => scalar_refs(expr, names),
                            crate::ast::CaseBody::Bool(expr) => bool_refs(expr, names),
                        }
                })
        }
        ScalarExpr::Tuple(fields) => fields.iter().any(|(_, expr)| scalar_refs(expr, names)),
        ScalarExpr::Rel(expr) => rel_refs(expr, names),
        ScalarExpr::Apply { args, .. } => args.iter().any(|arg| scalar_refs(arg, names)),
    }
}

fn rel_refs(expr: &RelExpr, names: &BTreeSet<Ident>) -> bool {
    match expr {
        RelExpr::Var(_) | RelExpr::Dee | RelExpr::Dum | RelExpr::Current => false,
        RelExpr::Apply { args, .. } => args.iter().any(|arg| scalar_refs(arg, names)),
        RelExpr::Literal { tuples, .. } => tuples.iter().any(|tuple| {
            tuple
                .fields
                .iter()
                .any(|(_, expr)| scalar_refs(expr, names))
        }),
        RelExpr::Let { value, body, .. } => rel_refs(value, names) || rel_refs(body, names),
        RelExpr::Project { input, .. }
        | RelExpr::Rename { input, .. }
        | RelExpr::Group { input, .. }
        | RelExpr::Ungroup { input, .. }
        | RelExpr::Wrap { input, .. }
        | RelExpr::Unwrap { input, .. }
        | RelExpr::TClose { input, .. } => rel_refs(input, names),
        RelExpr::Restrict { input, pred } => rel_refs(input, names) || bool_refs(pred, names),
        RelExpr::Join(left, right)
        | RelExpr::Times(left, right)
        | RelExpr::Union(left, right)
        | RelExpr::Minus(left, right)
        | RelExpr::Intersect(left, right)
        | RelExpr::Matching(left, right)
        | RelExpr::NotMatching(left, right) => rel_refs(left, names) || rel_refs(right, names),
        RelExpr::Extend { input, items } => {
            rel_refs(input, names) || items.iter().any(|(_, expr)| scalar_refs(expr, names))
        }
        RelExpr::Summarize { input, aggs, .. } => {
            rel_refs(input, names)
                || aggs
                    .iter()
                    .any(|agg| agg.arg.as_ref().is_some_and(|arg| scalar_refs(arg, names)))
        }
        RelExpr::Top {
            input, from, to, ..
        } => rel_refs(input, names) || scalar_refs(from, names) || scalar_refs(to, names),
    }
}

fn bool_refs(expr: &BoolExpr, names: &BTreeSet<Ident>) -> bool {
    match expr {
        BoolExpr::Lit(_) => false,
        BoolExpr::Value(scalar) => scalar_refs(scalar, names),
        BoolExpr::Not(inner) => bool_refs(inner, names),
        BoolExpr::And(left, right) | BoolExpr::Or(left, right) => {
            bool_refs(left, names) || bool_refs(right, names)
        }
        BoolExpr::Cmp(left, _, right) | BoolExpr::StartsWith(left, right) => {
            scalar_refs(left, names) || scalar_refs(right, names)
        }
        BoolExpr::RelCmp(_, _, _) | BoolExpr::Exists(_) => false,
        BoolExpr::Is { scrutinee, .. } => scalar_refs(scrutinee, names),
        BoolExpr::Case { scrutinee, arms } => {
            scalar_refs(scrutinee, names)
                || arms.iter().any(|arm| match &arm.body {
                    crate::ast::CaseBody::Bool(expr) => bool_refs(expr, names),
                    crate::ast::CaseBody::Scalar(expr) => scalar_refs(expr, names),
                })
        }
    }
}

fn builtin(name: &'static str) -> TypeRef {
    TypeRef::named(Ident::builtin(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::print::{expr_to_string, statement_to_string};
    use crate::ast::{CmpOp, Literal, RelExpr, ScalarExpr};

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

    #[test]
    fn finish_equals_the_hand_built_projection() {
        let built = rel("S")
            .restrict(attr("status").expect("status").ge(lit_int(20)))
            .join(rel("SP"))
            .project(["sno", "qty"])
            .finish()
            .expect("finish");
        let hand = RelExpr::Project {
            cols: ProjectList::Only(vec![ident("sno"), ident("qty")]),
            input: Box::new(RelExpr::Join(
                Box::new(RelExpr::Restrict {
                    input: Box::new(RelExpr::Var(ident("S"))),
                    pred: Box::new(BoolExpr::Cmp(
                        ScalarExpr::Attr {
                            qualifier: None,
                            name: ident("status"),
                        },
                        CmpOp::Ge,
                        ScalarExpr::Lit(Literal::Int(20)),
                    )),
                }),
                Box::new(RelExpr::Var(ident("SP"))),
            )),
        };
        assert_eq!(built, hand);
        assert_eq!(
            expr_to_string(&built),
            "(S WHERE status >= 20 JOIN SP) { sno, qty }"
        );
    }

    #[test]
    fn chained_extend_sees_the_previous_name_and_extend_all_does_not() {
        let chained = rel("S")
            .extend("a", lit_int(1))
            .extend("b", attr("a").expect("a"))
            .finish()
            .expect("chain");
        match &chained {
            RelExpr::Extend { items, input } => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].0.as_str(), "b");
                match input.as_ref() {
                    RelExpr::Extend { items, .. } => assert_eq!(items[0].0.as_str(), "a"),
                    other => panic!("inner extend, got {other:?}"),
                }
            }
            other => panic!("outer extend, got {other:?}"),
        }

        let simultaneous = rel("S")
            .extend_all(&[("a", lit_int(1)), ("b", attr("a").expect("a"))])
            .finish()
            .expect("all");
        match simultaneous {
            RelExpr::Extend { items, input } => {
                assert!(matches!(input.as_ref(), RelExpr::Var(_)));
                assert_eq!(items.len(), 2);
                assert!(matches!(items[1].1, ScalarExpr::Attr { .. }));
            }
            other => panic!("one extend, got {other:?}"),
        }
    }

    #[test]
    fn checked_extend_rejects_a_sibling_and_accepts_a_chain() {
        let mut snapshot = CatalogSnapshot::new();
        snapshot
            .insert("S", heading(vec![("city", named("Text"))]))
            .expect("insert");
        let base = snapshot.rel("S").expect("S");
        let err = base.attr("a").expect_err("sibling is not in scope");
        assert!(matches!(err.kind, ErrorKind::Type));

        let one = base.lit_int(1);
        let extended = base.extend("a", one).expect("a");
        let visible = extended.attr("a").expect("chain sees a");
        let typed = extended.extend("b", visible).expect("b");
        assert_eq!(typed.heading().len(), 3);
        assert_eq!(typed.heading().attrs()[1].name.as_str(), "a");
        assert_eq!(typed.heading().attrs()[2].name.as_str(), "b");
        assert_eq!(typed.heading().attrs()[2].ty, named("Int"));
    }

    #[test]
    fn checked_join_project_and_times() {
        let mut snapshot = CatalogSnapshot::new();
        snapshot
            .insert(
                "S",
                heading(vec![("sno", named("Sno")), ("city", named("Text"))]),
            )
            .expect("S");
        snapshot
            .insert(
                "SP",
                heading(vec![("sno", named("Sno")), ("qty", named("Int"))]),
            )
            .expect("SP");
        let joined = snapshot
            .rel("S")
            .expect("S")
            .join(snapshot.rel("SP").expect("SP"))
            .expect("join")
            .project(&["sno", "qty"])
            .expect("project");
        let names: Vec<_> = joined
            .heading()
            .attrs()
            .iter()
            .map(|attr| attr.name.as_str())
            .collect();
        assert_eq!(names, ["sno", "qty"]);

        let mut bad = CatalogSnapshot::new();
        bad.insert("S", heading(vec![("sno", named("Sno"))]))
            .expect("S");
        bad.insert("SP", heading(vec![("sno", named("Pno"))]))
            .expect("SP");
        let err = bad
            .rel("S")
            .expect("S")
            .join(bad.rel("SP").expect("SP"))
            .expect_err("types");
        assert!(matches!(err.kind, ErrorKind::Type));

        let err = snapshot
            .rel("S")
            .expect("S")
            .times(snapshot.rel("SP").expect("SP"))
            .expect_err("shared");
        assert!(matches!(err.kind, ErrorKind::Type));

        let err = snapshot
            .rel("S")
            .expect("S")
            .project(&["missing"])
            .expect_err("missing");
        assert!(matches!(err.kind, ErrorKind::Type));
    }

    #[test]
    fn statements_constructors_and_bad_names() {
        let stmt = assign("S", rel("S").finish().expect("S")).expect("assign");
        assert!(matches!(stmt, Statement::Writes(ref arms) if arms.len() == 1));

        let declared = union_type(
            "Option",
            &["T"],
            &[
                VariantDef {
                    name: ident("None"),
                    fields: vec![],
                },
                VariantDef {
                    name: ident("Some"),
                    fields: vec![(ident("value"), type_app("T", &[]).expect("T"))],
                },
            ],
            None,
        )
        .expect("type");
        assert_eq!(
            statement_to_string(&declared),
            "TYPE Option<T> UNION { None, Some { value T } }"
        );

        let value = construct(
            type_app("Option", &[type_app("Int", &[]).expect("Int")]).expect("app"),
            "Some",
            &[("value", lit_int(1))],
        )
        .expect("construct");
        assert_eq!(
            crate::ast::print::scalar_to_string(&value),
            "Option<Int>::Some { value 1 }"
        );

        assert!(rel("").finish().is_err());
        assert!(param(0).is_err());
        assert!(matches!(param(1).expect("one"), ScalarExpr::ParamPos(0)));
        assert!(
            rel("S")
                .extend_all(&[("a", lit_int(1)), ("a", lit_int(2))])
                .finish()
                .is_err()
        );
    }
}
