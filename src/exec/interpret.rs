//! Surface-algebra oracle.
//!
//! Evaluates a [`RelExpr`] against a name map, including `SUMMARIZE`, `GROUP`,
//! and `WRAP`. A `CASE` that matches no arm returns [`ErrorKind::Internal`],
//! which is the runtime side of the bind-time exhaustiveness check.
//!
//! [`RelExpr`]: crate::ast::RelExpr
//! [`ErrorKind::Unsupported`]: crate::error::ErrorKind::Unsupported
//! [`ErrorKind::Internal`]: crate::error::ErrorKind::Internal
//!
//! The executor is the first non-test caller. Until that pass, only tests reach this module.
#![cfg_attr(not(test), allow(dead_code))]

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use crate::ast::{
    AggFunc, AggItem, BinOp, BoolExpr, CaseArm, CaseBody, CmpOp, FieldPat, Pattern, ProjectList,
    RelCmpOp, RelExpr, ScalarExpr, TypeDef, UnaryOp, VariantDef,
};
use crate::error::{ConstraintKind, Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_TUPLE_BYTES, MAX_TYPE_APP_DEPTH, MAX_TYPE_PARAMS, MAX_VALUE_NESTING};
use crate::value::{Heading, Ident, RelationValue, Tuple, TypeRef, Value};

const MAX_EVAL_DEPTH: u32 = 256;
const OPTION_TYPE_ID: u32 = 10;
const FIRST_USER_TYPE_ID: u32 = 100;

/// Relations, parameters, and scalar types the oracle can see.
///
/// Built-in `Option` is installed at type id 10. Instantiations such as `Option<Int>`
/// allocate from 100 upward and stay for the life of this map.
#[derive(Debug)]
pub struct Env {
    rels: HashMap<Ident, RelationValue>,
    decls: HashMap<Ident, Decl>,
    inst: HashMap<TypeRef, Instantiation>,
    ids: HashMap<u32, TypeRef>,
    next_type_id: u32,
    params: Vec<Value>,
}

#[derive(Clone, Debug)]
enum Decl {
    Sum(SumDecl),
    Possrep(PossrepDecl),
}

#[derive(Clone, Debug)]
struct SumDecl {
    type_id: u32,
    params: Vec<Ident>,
    variants: Vec<VariantDef>,
    constraint: Option<BoolExpr>,
}

#[derive(Clone, Debug)]
struct PossrepDecl {
    type_id: u32,
    rep: TypeRef,
    constraint: Option<BoolExpr>,
}

#[derive(Clone, Debug)]
struct Instantiation {
    type_id: u32,
    variants: Vec<VariantDef>,
    constraint: Option<BoolExpr>,
}

#[derive(Clone, Debug)]
struct Typed {
    value: Value,
    ty: TypeRef,
}

struct Scope<'a> {
    row: Option<(&'a Heading, &'a Tuple)>,
    binders: BTreeMap<Ident, Typed>,
    /// A type constraint may not mention a relation.
    local: bool,
}

struct Types<'a> {
    heading: &'a Heading,
    binders: &'a BTreeMap<Ident, TypeRef>,
}

impl Env {
    /// An empty database with built-in `Option<T>`.
    pub fn new() -> Self {
        let mut env = Self {
            rels: HashMap::new(),
            decls: HashMap::new(),
            inst: HashMap::new(),
            ids: HashMap::new(),
            next_type_id: FIRST_USER_TYPE_ID,
            params: Vec::new(),
        };
        env.install_option();
        env
    }

    /// `$1` is `params[0]`.
    pub fn set_params(&mut self, params: Vec<Value>) {
        self.params = params;
    }

    /// Insert a base relation. The name must be new. Sum types in the heading are interned.
    pub fn insert_rel(&mut self, name: &str, relation: RelationValue) -> Result<()> {
        let name = Ident::new(name)?;
        if self.rels.contains_key(&name) {
            return Err(type_err(format!("duplicate relation `{name}`")));
        }
        self.intern_heading(relation.heading())?;
        self.rels.insert(name, relation);
        Ok(())
    }

    /// Register a possrep or a sum. A generic template cannot carry a constraint.
    pub fn define(&mut self, def: &TypeDef) -> Result<()> {
        match def {
            TypeDef::Possrep {
                name,
                rep,
                constraint,
            } => self.define_possrep(name, rep, constraint.clone()),
            TypeDef::Union {
                name,
                params,
                variants,
                constraint,
            } => self.define_sum(name, params, variants, constraint.clone()),
        }
    }

    fn install_option(&mut self) {
        let param = Ident::builtin("T");
        let decl = SumDecl {
            type_id: OPTION_TYPE_ID,
            params: vec![param.clone()],
            variants: vec![
                VariantDef {
                    name: Ident::builtin("None"),
                    fields: Vec::new(),
                },
                VariantDef {
                    name: Ident::builtin("Some"),
                    fields: vec![(Ident::builtin("value"), TypeRef::named(param))],
                },
            ],
            constraint: None,
        };
        self.decls.insert(Ident::builtin("Option"), Decl::Sum(decl));
    }

    fn define_possrep(
        &mut self,
        name: &Ident,
        rep: &TypeRef,
        constraint: Option<BoolExpr>,
    ) -> Result<()> {
        self.reserve_name(name)?;
        if !is_rep(rep) {
            return Err(type_err(
                "a possrep representation is BOOL, INT, TEXT, BYTES, or DEC",
            ));
        }
        let type_id = self.alloc_id()?;
        let key = TypeRef::named(name.clone());
        self.ids.insert(type_id, key);
        self.decls.insert(
            name.clone(),
            Decl::Possrep(PossrepDecl {
                type_id,
                rep: rep.clone(),
                constraint,
            }),
        );
        Ok(())
    }

    fn define_sum(
        &mut self,
        name: &Ident,
        params: &[Ident],
        variants: &[VariantDef],
        constraint: Option<BoolExpr>,
    ) -> Result<()> {
        self.reserve_name(name)?;
        if params.len() > MAX_TYPE_PARAMS {
            return Err(type_err(format!(
                "a sum has {} type parameters; the maximum is {MAX_TYPE_PARAMS}",
                params.len()
            )));
        }
        if variants.is_empty() {
            return Err(type_err("a sum needs a variant"));
        }
        if !params.is_empty() && constraint.is_some() {
            return Err(type_err("a generic sum cannot have a constraint"));
        }
        let mut seen_params = BTreeSet::new();
        for param in params {
            if !seen_params.insert(param) {
                return Err(type_err(format!("duplicate type parameter `{param}`")));
            }
        }
        let mut seen_variants = BTreeSet::new();
        for variant in variants {
            if !seen_variants.insert(&variant.name) {
                return Err(type_err(format!("duplicate variant `{}`", variant.name)));
            }
            let mut seen_fields = BTreeSet::new();
            for (field, ty) in &variant.fields {
                if !seen_fields.insert(field) {
                    return Err(type_err(format!(
                        "duplicate field `{field}` on `{}`",
                        variant.name
                    )));
                }
                self.check_field_type(name, params, ty)?;
            }
        }
        let type_id = self.alloc_id()?;
        let decl = SumDecl {
            type_id,
            params: params.to_vec(),
            variants: variants.to_vec(),
            constraint: constraint.clone(),
        };
        if params.is_empty() {
            let key = TypeRef::named(name.clone());
            self.ids.insert(type_id, key.clone());
            self.inst.insert(
                key,
                Instantiation {
                    type_id,
                    variants: variants.to_vec(),
                    constraint,
                },
            );
        }
        self.decls.insert(name.clone(), Decl::Sum(decl));
        Ok(())
    }

    fn reserve_name(&self, name: &Ident) -> Result<()> {
        if is_builtin(name) || self.decls.contains_key(name) {
            return Err(type_err(format!("type `{name}` already exists")));
        }
        Ok(())
    }

    fn check_field_type(&self, self_name: &Ident, params: &[Ident], ty: &TypeRef) -> Result<()> {
        let identity: Vec<TypeRef> = params.iter().cloned().map(TypeRef::named).collect();
        let substituted = substitute(ty, params, &identity, self_name)?;
        self.check_known(self_name, params, &substituted)
    }

    fn check_known(&self, self_name: &Ident, params: &[Ident], ty: &TypeRef) -> Result<()> {
        match ty {
            TypeRef::Dec { .. } => Ok(()),
            TypeRef::Tuple(heading) | TypeRef::Relation(heading) => {
                for attr in heading.attrs() {
                    self.check_known(self_name, params, &attr.ty)?;
                }
                Ok(())
            }
            TypeRef::Named { name, args } => {
                if name == self_name || (args.is_empty() && params.contains(name)) {
                    return Ok(());
                }
                if args.is_empty() && is_builtin(name) {
                    return Ok(());
                }
                match self.decls.get(name) {
                    Some(Decl::Sum(sum)) if args.len() == sum.params.len() => {
                        for arg in args {
                            self.check_known(self_name, params, arg)?;
                        }
                        Ok(())
                    }
                    Some(Decl::Possrep(_)) if args.is_empty() => Ok(()),
                    Some(_) => Err(type_err(format!(
                        "`{name}` expects a different number of type arguments"
                    ))),
                    None => Err(type_err(format!("unknown type `{name}`"))),
                }
            }
        }
    }

    fn alloc_id(&mut self) -> Result<u32> {
        let id = self.next_type_id;
        self.next_type_id = id.checked_add(1).ok_or_else(|| {
            Error::new(ErrorKind::Internal("type id"), "type id space is exhausted")
        })?;
        Ok(id)
    }

    fn lookup_sum(&mut self, name: &Ident, args: &[TypeRef]) -> Result<Instantiation> {
        let decl = match self.decls.get(name) {
            Some(Decl::Sum(sum)) => sum.clone(),
            Some(Decl::Possrep(_)) => {
                return Err(type_err(format!("`{name}` is a possrep")));
            }
            None => return Err(type_err(format!("unknown type `{name}`"))),
        };
        if args.len() != decl.params.len() {
            return Err(type_err(format!(
                "`{name}` expects {} type argument(s)",
                decl.params.len()
            )));
        }
        let key = applied(name.clone(), args);
        if let Some(inst) = self.inst.get(&key) {
            return Ok(inst.clone());
        }
        let depth = app_depth(&key);
        if depth > MAX_TYPE_APP_DEPTH {
            return Err(Error::new(
                ErrorKind::Limits(LimitKind::Depth),
                format!(
                    "type application is nested {depth} deep; the maximum is {MAX_TYPE_APP_DEPTH}"
                ),
            ));
        }
        let variants = decl
            .variants
            .iter()
            .map(|variant| substitute_variant(variant, &decl.params, args, name))
            .collect::<Result<Vec<_>>>()?;
        let type_id = if decl.params.is_empty() {
            decl.type_id
        } else {
            self.alloc_id()?
        };
        let inst = Instantiation {
            type_id,
            variants,
            constraint: if decl.params.is_empty() {
                decl.constraint.clone()
            } else {
                None
            },
        };
        self.ids.insert(type_id, key.clone());
        self.inst.insert(key, inst.clone());
        Ok(inst)
    }

    fn intern_heading(&mut self, heading: &Heading) -> Result<()> {
        for attr in heading.attrs() {
            self.intern_type(&attr.ty)?;
        }
        Ok(())
    }

    fn intern_type(&mut self, ty: &TypeRef) -> Result<()> {
        match ty {
            TypeRef::Dec { .. } => Ok(()),
            TypeRef::Tuple(heading) | TypeRef::Relation(heading) => self.intern_heading(heading),
            TypeRef::Named { name, args } => {
                for arg in args {
                    self.intern_type(arg)?;
                }
                let is_sum = matches!(self.decls.get(name), Some(Decl::Sum(_)));
                if is_sum {
                    self.lookup_sum(name, args)?;
                }
                Ok(())
            }
        }
    }

    fn possrep(&self, name: &Ident) -> Result<PossrepDecl> {
        match self.decls.get(name) {
            Some(Decl::Possrep(decl)) => Ok(decl.clone()),
            Some(Decl::Sum(_)) => Err(type_err(format!("`{name}` is a sum"))),
            None => Err(type_err(format!("unknown type `{name}`"))),
        }
    }
}

impl Scope<'static> {
    fn closed() -> Self {
        Self {
            row: None,
            binders: BTreeMap::new(),
            local: false,
        }
    }
}

impl<'a> Scope<'a> {
    fn row(heading: &'a Heading, tuple: &'a Tuple) -> Self {
        Self {
            row: Some((heading, tuple)),
            binders: BTreeMap::new(),
            local: false,
        }
    }

    fn with_binders(&self, extra: BTreeMap<Ident, Typed>) -> Scope<'a> {
        let mut binders = self.binders.clone();
        binders.extend(extra);
        Scope {
            row: self.row,
            binders,
            local: self.local,
        }
    }
}

/// Evaluate `expr`. Instantiations created along the way stay in `env`.
pub fn interpret(env: &mut Env, expr: &RelExpr) -> Result<RelationValue> {
    eval_rel(env, expr, 0)
}

fn eval_rel(env: &mut Env, expr: &RelExpr, depth: u32) -> Result<RelationValue> {
    let depth = deepen(depth)?;
    match expr {
        RelExpr::Var(name) => env
            .rels
            .get(name)
            .cloned()
            .ok_or_else(|| type_err(format!("unknown relation `{name}`"))),
        RelExpr::Dee => RelationValue::try_new(Heading::empty(), [Tuple::new(Vec::<Value>::new())]),
        RelExpr::Dum => RelationValue::try_new(Heading::empty(), []),
        RelExpr::Literal { heading, tuples } => eval_literal(env, heading.as_ref(), tuples, depth),
        RelExpr::Let { name, value, body } => eval_let(env, name, value, body, depth),
        RelExpr::Project { input, cols } => {
            let relation = eval_rel(env, input, depth)?;
            eval_project(&relation, cols)
        }
        RelExpr::Rename { input, map } => {
            let relation = eval_rel(env, input, depth)?;
            let heading = rename_heading(relation.heading(), map)?;
            RelationValue::try_new(heading, relation.iter().cloned())
        }
        RelExpr::Restrict { input, pred } => {
            let relation = eval_rel(env, input, depth)?;
            let types = Types {
                heading: relation.heading(),
                binders: &NO_TYPES,
            };
            infer_bool(env, &types, pred)?;
            let mut rows = Vec::new();
            for tuple in relation.iter() {
                let scope = Scope::row(relation.heading(), tuple);
                if eval_bool(env, &scope, pred, depth)? {
                    rows.push(tuple.clone());
                }
            }
            RelationValue::try_new(relation.heading().clone(), rows)
        }
        RelExpr::Join(left, right) => {
            let left = eval_rel(env, left, depth)?;
            let right = eval_rel(env, right, depth)?;
            check_shared_types(left.heading(), right.heading())?;
            join_values(env, left, right)
        }
        RelExpr::Times(left, right) => {
            let left = eval_rel(env, left, depth)?;
            let right = eval_rel(env, right, depth)?;
            if !shared_names(left.heading(), right.heading()).is_empty() {
                return Err(type_err("TIMES shares an attribute name"));
            }
            join_values(env, left, right)
        }
        RelExpr::Union(left, right) => eval_set(env, left, right, SetOp::Union, depth),
        RelExpr::Minus(left, right) => eval_set(env, left, right, SetOp::Minus, depth),
        RelExpr::Intersect(left, right) => eval_set(env, left, right, SetOp::Intersect, depth),
        RelExpr::Matching(left, right) => eval_semi(env, left, right, false, depth),
        RelExpr::NotMatching(left, right) => eval_semi(env, left, right, true, depth),
        RelExpr::Extend { input, items } => eval_extend(env, input, items, depth),
        RelExpr::Summarize { input, by, aggs } => eval_summarize(env, input, by, aggs, depth),
        RelExpr::Group {
            input,
            cols,
            as_name,
        } => eval_group(env, input, cols, as_name, depth),
        RelExpr::Ungroup { input, attr } => eval_ungroup(env, input, attr, depth),
        RelExpr::Wrap {
            input,
            cols,
            as_name,
        } => eval_wrap(env, input, cols, as_name, depth),
        RelExpr::Unwrap { input, attr } => eval_unwrap(env, input, attr, depth),
    }
}

#[derive(Clone, Copy)]
enum SetOp {
    Union,
    Minus,
    Intersect,
}

fn eval_let(
    env: &mut Env,
    name: &Ident,
    value: &RelExpr,
    body: &RelExpr,
    depth: u32,
) -> Result<RelationValue> {
    let value = eval_rel(env, value, depth)?;
    let saved = env.rels.insert(name.clone(), value);
    let result = eval_rel(env, body, depth);
    match saved {
        Some(old) => {
            env.rels.insert(name.clone(), old);
        }
        None => {
            env.rels.remove(name);
        }
    }
    result
}

fn eval_literal(
    env: &mut Env,
    heading: Option<&Heading>,
    tuples: &[crate::ast::TupleLit],
    depth: u32,
) -> Result<RelationValue> {
    let scope = Scope::closed();
    if let Some(heading) = heading {
        env.intern_heading(heading)?;
        let mut rows = Vec::with_capacity(tuples.len());
        for tuple in tuples {
            rows.push(eval_tuple_lit(env, &scope, heading, tuple, depth)?);
        }
        return RelationValue::try_new(heading.clone(), rows);
    }
    let Some(first) = tuples.first() else {
        return Err(type_err("an inferred relation literal needs a tuple"));
    };
    if first.fields.is_empty() {
        return Err(type_err("an inferred tuple needs a field"));
    }
    let mut names = Vec::with_capacity(first.fields.len());
    let mut seen = BTreeSet::new();
    let mut first_values = Vec::with_capacity(first.fields.len());
    let mut attrs = Vec::with_capacity(first.fields.len());
    for (name, expr) in &first.fields {
        if !seen.insert(name.clone()) {
            return Err(type_err(format!("duplicate attribute `{name}`")));
        }
        let typed = eval_scalar(env, &scope, expr, depth)?;
        names.push(name.clone());
        attrs.push((name.clone(), typed.ty));
        first_values.push(typed.value);
    }
    let heading = Heading::try_new(attrs)?;
    let mut rows = vec![Tuple::new(first_values)];
    for tuple in tuples.iter().skip(1) {
        rows.push(eval_named_tuple(
            env, &scope, &heading, &names, tuple, depth,
        )?);
    }
    RelationValue::try_new(heading, rows)
}

fn eval_named_tuple(
    env: &mut Env,
    scope: &Scope,
    heading: &Heading,
    names: &[Ident],
    tuple: &crate::ast::TupleLit,
    depth: u32,
) -> Result<Tuple> {
    if tuple.fields.len() != names.len()
        || tuple
            .fields
            .iter()
            .zip(names)
            .any(|((name, _), expected)| name != expected)
    {
        return Err(type_err("tuple does not match the inferred heading"));
    }
    eval_tuple_lit(env, scope, heading, tuple, depth)
}

fn eval_tuple_lit(
    env: &mut Env,
    scope: &Scope,
    heading: &Heading,
    tuple: &crate::ast::TupleLit,
    depth: u32,
) -> Result<Tuple> {
    let mut provided = BTreeMap::new();
    for (name, expr) in &tuple.fields {
        if provided.contains_key(name) {
            return Err(type_err(format!("duplicate attribute `{name}`")));
        }
        let typed = eval_scalar(env, scope, expr, depth)?;
        let Some(attr) = heading.get(name) else {
            return Err(type_err(format!("unknown attribute `{name}`")));
        };
        if typed.ty != attr.ty {
            return Err(type_err(format!("attribute `{name}` has the wrong type")));
        }
        provided.insert(name.clone(), typed.value);
    }
    if provided.len() != heading.len() {
        return Err(type_err("tuple is missing an attribute"));
    }
    let mut values = Vec::with_capacity(heading.len());
    for attr in heading.attrs() {
        let Some(value) = provided.remove(&attr.name) else {
            return Err(internal("tuple field"));
        };
        values.push(value);
    }
    Ok(Tuple::new(values))
}

fn eval_project(relation: &RelationValue, cols: &ProjectList) -> Result<RelationValue> {
    let heading = match cols {
        ProjectList::Only(names) => project_only(relation.heading(), names)?,
        ProjectList::AllBut(names) => project_all_but(relation.heading(), names)?,
    };
    let mut rows = Vec::new();
    for tuple in relation.iter() {
        let mut values = Vec::with_capacity(heading.len());
        for attr in heading.attrs() {
            values.push(slot(relation.heading(), tuple, &attr.name)?.clone());
        }
        rows.push(Tuple::new(values));
    }
    RelationValue::try_new(heading, rows)
}

fn eval_set(
    env: &mut Env,
    left: &RelExpr,
    right: &RelExpr,
    op: SetOp,
    depth: u32,
) -> Result<RelationValue> {
    let left = eval_rel(env, left, depth)?;
    let right = eval_rel(env, right, depth)?;
    if left.heading() != right.heading() {
        return Err(type_err("set operands have different headings"));
    }
    let right_rows: BTreeSet<Tuple> = right
        .iter()
        .map(|tuple| align_tuple(right.heading(), tuple, left.heading()))
        .collect::<Result<_>>()?;
    let rows = left.iter().filter(|tuple| match op {
        SetOp::Union => true,
        SetOp::Minus => !right_rows.contains(*tuple),
        SetOp::Intersect => right_rows.contains(*tuple),
    });
    let mut out: Vec<Tuple> = rows.cloned().collect();
    if matches!(op, SetOp::Union) {
        out.extend(right_rows);
    }
    RelationValue::try_new(left.heading().clone(), out)
}

fn eval_semi(
    env: &mut Env,
    left: &RelExpr,
    right: &RelExpr,
    anti: bool,
    depth: u32,
) -> Result<RelationValue> {
    let left = eval_rel(env, left, depth)?;
    let right = eval_rel(env, right, depth)?;
    check_shared_types(left.heading(), right.heading())?;
    let shared = shared_names(left.heading(), right.heading());
    let mut rows = Vec::new();
    for tuple in left.iter() {
        let mut matched = false;
        for other in right.iter() {
            if tuples_agree(env, left.heading(), tuple, right.heading(), other, &shared)? {
                matched = true;
                break;
            }
        }
        if matched != anti {
            rows.push(tuple.clone());
        }
    }
    RelationValue::try_new(left.heading().clone(), rows)
}

fn tuples_agree(
    env: &Env,
    left_h: &Heading,
    left_t: &Tuple,
    right_h: &Heading,
    right_t: &Tuple,
    shared: &[Ident],
) -> Result<bool> {
    for name in shared {
        let ty = attr_ty(left_h, name)?;
        let order = cmp_value(
            env,
            ty,
            slot(left_h, left_t, name)?,
            ty,
            slot(right_h, right_t, name)?,
        )?;
        if order != Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

fn eval_extend(
    env: &mut Env,
    input: &RelExpr,
    items: &[(Ident, ScalarExpr)],
    depth: u32,
) -> Result<RelationValue> {
    let relation = eval_rel(env, input, depth)?;
    let types = Types {
        heading: relation.heading(),
        binders: &NO_TYPES,
    };
    let mut extra = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    for (name, expr) in items {
        if relation.heading().get(name).is_some() || !seen.insert(name.clone()) {
            return Err(type_err(format!("extend name `{name}` already exists")));
        }
        extra.push((name.clone(), infer_scalar(env, &types, expr)?));
    }
    let mut attrs: Vec<(Ident, TypeRef)> = relation
        .heading()
        .attrs()
        .iter()
        .map(|attr| (attr.name.clone(), attr.ty.clone()))
        .collect();
    attrs.extend(extra);
    let heading = Heading::try_new(attrs)?;
    let mut rows = Vec::new();
    for tuple in relation.iter() {
        let scope = Scope::row(relation.heading(), tuple);
        let mut values: Vec<Value> = tuple.values().to_vec();
        for (name, expr) in items {
            let typed = eval_scalar(env, &scope, expr, depth)?;
            let expected = heading.get(name).ok_or_else(|| internal("extend name"))?;
            if typed.ty != expected.ty {
                return Err(internal("scalar type changed"));
            }
            values.push(typed.value);
        }
        rows.push(Tuple::new(values));
    }
    RelationValue::try_new(heading, rows)
}

struct AggPlan {
    func: AggFunc,
    arg: Option<ScalarExpr>,
    ty: TypeRef,
}

struct SummaryPlan {
    heading: Heading,
    key_ords: Vec<usize>,
    aggs: Vec<AggPlan>,
}

fn eval_summarize(
    env: &mut Env,
    input: &RelExpr,
    by: &[Ident],
    aggs: &[AggItem],
    depth: u32,
) -> Result<RelationValue> {
    let input = eval_rel(env, input, depth)?;
    let plan = plan_summarize(env, input.heading(), by, aggs)?;
    let heading = input.heading().clone();
    if by.is_empty() {
        let members: Vec<Tuple> = input.iter().cloned().collect();
        let row = summarize_one(
            env,
            &heading,
            &plan,
            &Tuple::new(Vec::new()),
            &members,
            depth,
        )?;
        return RelationValue::try_new(plan.heading, [row]);
    }
    if input.is_empty() {
        return RelationValue::try_new(plan.heading, []);
    }
    let mut rows = Vec::new();
    for (key, members) in bucket(&input, &plan.key_ords)? {
        rows.push(summarize_one(env, &heading, &plan, &key, &members, depth)?);
    }
    RelationValue::try_new(plan.heading, rows)
}

fn plan_summarize(
    env: &mut Env,
    input: &Heading,
    by: &[Ident],
    aggs: &[AggItem],
) -> Result<SummaryPlan> {
    let types = Types {
        heading: input,
        binders: &NO_TYPES,
    };
    let mut seen = BTreeSet::new();
    let mut key_ords = Vec::new();
    let mut attrs = Vec::new();
    for name in by {
        let attr = input
            .get(name)
            .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))?;
        if !seen.insert(name.clone()) {
            return Err(type_err(format!("duplicate summary attribute `{name}`")));
        }
        key_ords.push(usize::from(attr.ordinal));
        attrs.push((name.clone(), attr.ty.clone()));
    }
    let mut planned = Vec::with_capacity(aggs.len());
    for agg in aggs {
        if !seen.insert(agg.name.clone()) {
            return Err(type_err(format!(
                "duplicate summary attribute `{}`",
                agg.name
            )));
        }
        let ty = summary_type(env, &types, agg)?;
        attrs.push((agg.name.clone(), ty.clone()));
        planned.push(AggPlan {
            func: agg.func,
            arg: agg.arg.clone(),
            ty,
        });
    }
    Ok(SummaryPlan {
        heading: Heading::try_new(attrs)?,
        key_ords,
        aggs: planned,
    })
}

fn summary_type(env: &mut Env, types: &Types, agg: &AggItem) -> Result<TypeRef> {
    match agg.func {
        AggFunc::Count => {
            if agg.arg.is_some() {
                return Err(type_err("COUNT takes no argument"));
            }
            Ok(builtin("Int"))
        }
        AggFunc::Sum | AggFunc::Min | AggFunc::Max => {
            let ty = infer_scalar(env, types, aggregate_arg(agg)?)?;
            if !is_numeric(&ty) {
                return Err(type_err("SUM, MIN, and MAX need Int or Dec"));
            }
            Ok(ty)
        }
        AggFunc::And | AggFunc::Or => {
            let ty = infer_scalar(env, types, aggregate_arg(agg)?)?;
            if ty != builtin("Bool") {
                return Err(type_err("AND and OR need Bool"));
            }
            Ok(ty)
        }
    }
}

fn aggregate_arg(agg: &AggItem) -> Result<&ScalarExpr> {
    agg.arg
        .as_ref()
        .ok_or_else(|| type_err("aggregate needs an argument"))
}

fn summarize_one(
    env: &mut Env,
    heading: &Heading,
    plan: &SummaryPlan,
    key: &Tuple,
    members: &[Tuple],
    depth: u32,
) -> Result<Tuple> {
    let mut values = key.values().to_vec();
    for agg in &plan.aggs {
        values.push(aggregate(env, heading, agg, members, depth)?);
    }
    Ok(Tuple::new(values))
}

fn aggregate(
    env: &mut Env,
    heading: &Heading,
    agg: &AggPlan,
    members: &[Tuple],
    depth: u32,
) -> Result<Value> {
    if agg.func == AggFunc::Count {
        let count = i64::try_from(members.len()).map_err(|_| arith("COUNT overflow"))?;
        return Ok(Value::Int(count));
    }
    let expr = agg
        .arg
        .as_ref()
        .ok_or_else(|| internal("aggregate argument"))?;
    if members.is_empty() {
        return Err(empty_aggregate(agg.func));
    }
    match agg.func {
        AggFunc::Count => Err(internal("aggregate argument")),
        AggFunc::Sum => fold_sum(env, heading, expr, &agg.ty, members, depth),
        AggFunc::Min => fold_extreme(env, heading, expr, &agg.ty, members, depth, true),
        AggFunc::Max => fold_extreme(env, heading, expr, &agg.ty, members, depth, false),
        AggFunc::And => fold_bool(env, heading, expr, &agg.ty, members, depth, true),
        AggFunc::Or => fold_bool(env, heading, expr, &agg.ty, members, depth, false),
    }
}

fn empty_aggregate(func: AggFunc) -> Error {
    let name = match func {
        AggFunc::Sum => "SUM",
        AggFunc::Min => "MIN",
        AggFunc::Max => "MAX",
        AggFunc::And => "AND",
        AggFunc::Or => "OR",
        AggFunc::Count => "COUNT",
    };
    arith(format!("{name} of an empty group"))
}

fn fold_sum(
    env: &mut Env,
    heading: &Heading,
    expr: &ScalarExpr,
    ty: &TypeRef,
    members: &[Tuple],
    depth: u32,
) -> Result<Value> {
    let Some((first, rest)) = members.split_first() else {
        return Err(internal("empty aggregate"));
    };
    let mut acc = eval_member(env, heading, expr, ty, first, depth)?;
    for tuple in rest {
        let next = eval_member(env, heading, expr, ty, tuple, depth)?;
        acc = eval_binary(
            BinOp::Add,
            Typed {
                value: acc,
                ty: ty.clone(),
            },
            Typed {
                value: next,
                ty: ty.clone(),
            },
        )?
        .value;
    }
    Ok(acc)
}

fn fold_extreme(
    env: &mut Env,
    heading: &Heading,
    expr: &ScalarExpr,
    ty: &TypeRef,
    members: &[Tuple],
    depth: u32,
    want_min: bool,
) -> Result<Value> {
    let Some((first, rest)) = members.split_first() else {
        return Err(internal("empty aggregate"));
    };
    let mut best = eval_member(env, heading, expr, ty, first, depth)?;
    for tuple in rest {
        let next = eval_member(env, heading, expr, ty, tuple, depth)?;
        let order = cmp_value(env, ty, &best, ty, &next)?;
        let replace = if want_min {
            order == Ordering::Greater
        } else {
            order == Ordering::Less
        };
        if replace {
            best = next;
        }
    }
    Ok(best)
}

fn fold_bool(
    env: &mut Env,
    heading: &Heading,
    expr: &ScalarExpr,
    ty: &TypeRef,
    members: &[Tuple],
    depth: u32,
    conjunction: bool,
) -> Result<Value> {
    let mut acc = conjunction;
    for tuple in members {
        let next = eval_member(env, heading, expr, ty, tuple, depth)?;
        let Value::Bool(bit) = next else {
            return Err(internal("boolean aggregate"));
        };
        acc = if conjunction { acc && bit } else { acc || bit };
    }
    Ok(Value::Bool(acc))
}

fn eval_member(
    env: &mut Env,
    heading: &Heading,
    expr: &ScalarExpr,
    ty: &TypeRef,
    tuple: &Tuple,
    depth: u32,
) -> Result<Value> {
    let scope = Scope::row(heading, tuple);
    let typed = eval_scalar(env, &scope, expr, depth)?;
    if typed.ty != *ty {
        return Err(internal("scalar type changed"));
    }
    Ok(typed.value)
}

struct PackPlan {
    heading: Heading,
    nested: Heading,
    keep: Vec<usize>,
    packed: Vec<usize>,
}

fn eval_group(
    env: &mut Env,
    input: &RelExpr,
    cols: &[Ident],
    as_name: &Ident,
    depth: u32,
) -> Result<RelationValue> {
    let input = eval_rel(env, input, depth)?;
    let plan = plan_pack(input.heading(), cols, as_name, true)?;
    if input.is_empty() {
        return grouped_empty(plan);
    }
    let mut rows = Vec::new();
    for (key, members) in bucket(&input, &plan.keep)? {
        rows.push(grouped_row(&plan, &key, &members)?);
    }
    RelationValue::try_new(plan.heading, rows)
}

fn grouped_empty(plan: PackPlan) -> Result<RelationValue> {
    if !plan.keep.is_empty() {
        return RelationValue::try_new(plan.heading, []);
    }
    let value = Value::Relation(RelationValue::try_new(plan.nested, [])?);
    check_nesting(&value)?;
    RelationValue::try_new(plan.heading, [Tuple::new(vec![value])])
}

fn grouped_row(plan: &PackPlan, key: &Tuple, members: &[Tuple]) -> Result<Tuple> {
    let mut nested_rows = Vec::with_capacity(members.len());
    for tuple in members {
        nested_rows.push(Tuple::new(taken(tuple, &plan.packed)?));
    }
    let value = Value::Relation(RelationValue::try_new(plan.nested.clone(), nested_rows)?);
    check_nesting(&value)?;
    let mut values = key.values().to_vec();
    values.push(value);
    Ok(Tuple::new(values))
}

fn eval_wrap(
    env: &mut Env,
    input: &RelExpr,
    cols: &[Ident],
    as_name: &Ident,
    depth: u32,
) -> Result<RelationValue> {
    let input = eval_rel(env, input, depth)?;
    let plan = plan_pack(input.heading(), cols, as_name, false)?;
    let mut rows = Vec::new();
    for tuple in input.iter() {
        let mut values = taken(tuple, &plan.keep)?;
        let wrapped = Value::Tuple(Tuple::new(taken(tuple, &plan.packed)?));
        check_nesting(&wrapped)?;
        values.push(wrapped);
        rows.push(Tuple::new(values));
    }
    RelationValue::try_new(plan.heading, rows)
}

fn plan_pack(input: &Heading, cols: &[Ident], as_name: &Ident, relation: bool) -> Result<PackPlan> {
    let mut packed_names = BTreeSet::new();
    let mut packed = Vec::new();
    let mut nested_attrs = Vec::new();
    for name in cols {
        let attr = input
            .get(name)
            .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))?;
        if !packed_names.insert(name.clone()) {
            return Err(type_err(format!("duplicate attribute `{name}`")));
        }
        packed.push(usize::from(attr.ordinal));
        nested_attrs.push((name.clone(), attr.ty.clone()));
    }
    let nested = Heading::try_new(nested_attrs)?;
    let nested_ty = if relation {
        TypeRef::Relation(nested.clone())
    } else {
        TypeRef::Tuple(nested.clone())
    };
    let mut keep = Vec::new();
    let mut attrs = Vec::new();
    for attr in input.attrs() {
        if packed_names.contains(&attr.name) {
            continue;
        }
        if &attr.name == as_name {
            return Err(type_err(format!("duplicate attribute `{as_name}`")));
        }
        keep.push(usize::from(attr.ordinal));
        attrs.push((attr.name.clone(), attr.ty.clone()));
    }
    attrs.push((as_name.clone(), nested_ty));
    Ok(PackPlan {
        heading: Heading::try_new(attrs)?,
        nested,
        keep,
        packed,
    })
}

fn eval_ungroup(env: &mut Env, input: &RelExpr, attr: &Ident, depth: u32) -> Result<RelationValue> {
    let input = eval_rel(env, input, depth)?;
    let (heading, nested, pos) = plan_unpack(input.heading(), attr, true)?;
    let mut rows = Vec::new();
    for tuple in input.iter() {
        let Some(value) = tuple.values().get(pos) else {
            return Err(internal("tuple shorter than its heading"));
        };
        let Value::Relation(inner) = value else {
            return Err(type_err(format!("`{attr}` is not a relation value")));
        };
        if inner.heading() != &nested {
            return Err(type_err(format!(
                "`{attr}` relation heading does not match its type"
            )));
        }
        if inner.is_empty() {
            continue;
        }
        for nested_tuple in inner.iter() {
            let aligned = align_tuple(inner.heading(), nested_tuple, &nested)?;
            rows.push(splice(tuple, pos, &aligned)?);
        }
    }
    RelationValue::try_new(heading, rows)
}

fn eval_unwrap(env: &mut Env, input: &RelExpr, attr: &Ident, depth: u32) -> Result<RelationValue> {
    let input = eval_rel(env, input, depth)?;
    let (heading, nested, pos) = plan_unpack(input.heading(), attr, false)?;
    let mut rows = Vec::new();
    for tuple in input.iter() {
        let Some(value) = tuple.values().get(pos) else {
            return Err(internal("tuple shorter than its heading"));
        };
        let Value::Tuple(inner) = value else {
            return Err(type_err(format!("`{attr}` is not a tuple value")));
        };
        if inner.len() != nested.len() {
            return Err(type_err(format!(
                "`{attr}` tuple width does not match its type"
            )));
        }
        rows.push(splice(tuple, pos, inner)?);
    }
    RelationValue::try_new(heading, rows)
}

fn plan_unpack(input: &Heading, name: &Ident, relation: bool) -> Result<(Heading, Heading, usize)> {
    let found = input
        .get(name)
        .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))?;
    let nested = match &found.ty {
        TypeRef::Relation(heading) if relation => heading.clone(),
        TypeRef::Tuple(heading) if !relation => heading.clone(),
        _ => {
            return Err(type_err(format!(
                "`{name}` is not a {} value",
                if relation { "relation" } else { "tuple" }
            )));
        }
    };
    for inner in nested.attrs() {
        if input.get(&inner.name).is_some() {
            return Err(type_err(format!(
                "ungrouped attribute `{}` collides with an outer name",
                inner.name
            )));
        }
    }
    let mut attrs = Vec::new();
    for outer in input.attrs() {
        if &outer.name == name {
            for inner in nested.attrs() {
                attrs.push((inner.name.clone(), inner.ty.clone()));
            }
        } else {
            attrs.push((outer.name.clone(), outer.ty.clone()));
        }
    }
    Ok((Heading::try_new(attrs)?, nested, usize::from(found.ordinal)))
}

fn splice(outer: &Tuple, pos: usize, inner: &Tuple) -> Result<Tuple> {
    let mut values = Vec::new();
    let mut replaced = false;
    for (index, value) in outer.values().iter().enumerate() {
        if index == pos {
            values.extend(inner.values().iter().cloned());
            replaced = true;
        } else {
            values.push(value.clone());
        }
    }
    if !replaced {
        return Err(internal("tuple shorter than its heading"));
    }
    Ok(Tuple::new(values))
}

fn bucket(relation: &RelationValue, key_ords: &[usize]) -> Result<BTreeMap<Tuple, Vec<Tuple>>> {
    let mut groups: BTreeMap<Tuple, Vec<Tuple>> = BTreeMap::new();
    for tuple in relation.iter() {
        let key = Tuple::new(taken(tuple, key_ords)?);
        groups.entry(key).or_default().push(tuple.clone());
    }
    Ok(groups)
}

fn taken(tuple: &Tuple, ordinals: &[usize]) -> Result<Vec<Value>> {
    let mut values = Vec::with_capacity(ordinals.len());
    for &index in ordinals {
        let Some(value) = tuple.values().get(index) else {
            return Err(internal("tuple shorter than its heading"));
        };
        values.push(value.clone());
    }
    Ok(values)
}

fn join_values(env: &Env, left: RelationValue, right: RelationValue) -> Result<RelationValue> {
    let heading = joined_heading(left.heading(), right.heading())?;
    let shared = shared_names(left.heading(), right.heading());
    let mut rows = Vec::new();
    for left_tuple in left.iter() {
        for right_tuple in right.iter() {
            if tuples_agree(
                env,
                left.heading(),
                left_tuple,
                right.heading(),
                right_tuple,
                &shared,
            )? {
                rows.push(join_tuple(
                    left.heading(),
                    left_tuple,
                    right.heading(),
                    right_tuple,
                    &heading,
                )?);
            }
        }
    }
    RelationValue::try_new(heading, rows)
}

fn join_tuple(
    left_h: &Heading,
    left_t: &Tuple,
    right_h: &Heading,
    right_t: &Tuple,
    heading: &Heading,
) -> Result<Tuple> {
    let mut values = Vec::with_capacity(heading.len());
    for attr in heading.attrs() {
        let (heading, tuple) = if left_h.get(&attr.name).is_some() {
            (left_h, left_t)
        } else {
            (right_h, right_t)
        };
        values.push(slot(heading, tuple, &attr.name)?.clone());
    }
    Ok(Tuple::new(values))
}

fn eval_scalar(env: &mut Env, scope: &Scope, expr: &ScalarExpr, depth: u32) -> Result<Typed> {
    let depth = deepen(depth)?;
    match expr {
        ScalarExpr::Attr { qualifier, name } => eval_attr(scope, qualifier.as_ref(), name),
        ScalarExpr::Lit(lit) => Ok(eval_lit(lit)),
        ScalarExpr::ParamPos(index) => {
            let value = env
                .params
                .get(*index as usize)
                .cloned()
                .ok_or_else(|| type_err(format!("parameter ${} is not bound", index + 1)))?;
            let ty = type_of_value(env, &value)?;
            Ok(Typed { value, ty })
        }
        ScalarExpr::ParamNamed(_) => Err(unsupported("named parameter")),
        ScalarExpr::Selector { ty, arg } => eval_selector(env, scope, ty, arg, depth),
        ScalarExpr::The(arg) => eval_the(env, scope, arg, depth),
        ScalarExpr::Cast { expr, ty } => eval_cast(env, scope, expr, ty, depth),
        ScalarExpr::Unary { op, expr } => {
            let value = eval_scalar(env, scope, expr, depth)?;
            let value = eval_unary(op, value)?;
            Ok(value)
        }
        ScalarExpr::Binary { op, left, right } => {
            let left = eval_scalar(env, scope, left, depth)?;
            let right = eval_scalar(env, scope, right, depth)?;
            eval_binary(*op, left, right)
        }
        ScalarExpr::If { cond, then_, else_ } => {
            let binders = type_binders(scope);
            let fallback = Heading::empty();
            let heading = scope.row.map(|(heading, _)| heading).unwrap_or(&fallback);
            let types = Types {
                heading,
                binders: &binders,
            };
            let then_ty = infer_scalar(env, &types, then_)?;
            let else_ty = infer_scalar(env, &types, else_)?;
            if then_ty != else_ty {
                return Err(type_err("IF branches have different types"));
            }
            let branch = if eval_bool(env, scope, cond, depth)? {
                then_
            } else {
                else_
            };
            eval_scalar(env, scope, branch, depth)
        }
        ScalarExpr::Construct {
            ty,
            args,
            variant,
            fields,
        } => eval_construct(env, scope, ty, args, variant, fields, depth),
        ScalarExpr::Case { scrutinee, arms } => {
            eval_case_scalar(env, scope, scrutinee, arms, depth)
        }
    }
}

fn eval_attr(scope: &Scope, qualifier: Option<&Ident>, name: &Ident) -> Result<Typed> {
    if qualifier.is_some() {
        return Err(unsupported("qualified attribute"));
    }
    if let Some(bound) = scope.binders.get(name) {
        return Ok(bound.clone());
    }
    let Some((heading, tuple)) = scope.row else {
        return Err(type_err(format!("unknown attribute `{name}`")));
    };
    let attr = heading
        .get(name)
        .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))?;
    let value = slot(heading, tuple, name)?.clone();
    Ok(Typed {
        value,
        ty: attr.ty.clone(),
    })
}

fn eval_lit(lit: &crate::ast::Literal) -> Typed {
    match lit {
        crate::ast::Literal::Bool(value) => Typed {
            value: Value::Bool(*value),
            ty: builtin("Bool"),
        },
        crate::ast::Literal::Int(value) => Typed {
            value: Value::Int(*value),
            ty: builtin("Int"),
        },
        crate::ast::Literal::Text(value) => Typed {
            value: Value::Text(value.clone()),
            ty: builtin("Text"),
        },
        crate::ast::Literal::Bytes(value) => Typed {
            value: Value::Bytes(value.clone()),
            ty: builtin("Bytes"),
        },
    }
}

fn eval_selector(
    env: &mut Env,
    scope: &Scope,
    name: &Ident,
    arg: &ScalarExpr,
    depth: u32,
) -> Result<Typed> {
    let decl = env.possrep(name)?;
    let arg = eval_scalar(env, scope, arg, depth)?;
    if arg.ty != decl.rep {
        return Err(type_err(format!(
            "selector `{name}` expects its representation"
        )));
    }
    if let Some(constraint) = &decl.constraint {
        run_constraint(env, name, constraint, arg.clone(), depth)?;
    }
    Ok(Typed {
        value: Value::Nominal {
            type_id: decl.type_id,
            rep: Box::new(arg.value),
        },
        ty: TypeRef::named(name.clone()),
    })
}

fn eval_the(env: &mut Env, scope: &Scope, arg: &ScalarExpr, depth: u32) -> Result<Typed> {
    let arg = eval_scalar(env, scope, arg, depth)?;
    let TypeRef::Named { name, args } = &arg.ty else {
        return Err(type_err("THE expects a possrep"));
    };
    if !args.is_empty() {
        return Err(type_err("THE expects a possrep"));
    }
    let decl = env.possrep(name)?;
    let Value::Nominal { type_id, rep } = arg.value else {
        return Err(type_err("THE expects a possrep value"));
    };
    if type_id != decl.type_id {
        return Err(type_err("possrep value does not match its type"));
    }
    Ok(Typed {
        value: *rep,
        ty: decl.rep,
    })
}

fn eval_cast(
    env: &mut Env,
    scope: &Scope,
    expr: &ScalarExpr,
    target: &TypeRef,
    depth: u32,
) -> Result<Typed> {
    let value = eval_scalar(env, scope, expr, depth)?;
    if &value.ty == target {
        return Ok(Typed {
            value: value.value,
            ty: target.clone(),
        });
    }
    if let TypeRef::Named { name, args } = target
        && args.is_empty()
        && let Ok(decl) = env.possrep(name)
    {
        if value.ty != decl.rep {
            return Err(type_err(format!("cannot cast to `{name}`")));
        }
        if let Some(constraint) = &decl.constraint {
            run_constraint(env, name, constraint, value.clone(), depth)?;
        }
        return Ok(Typed {
            value: Value::Nominal {
                type_id: decl.type_id,
                rep: Box::new(value.value),
            },
            ty: target.clone(),
        });
    }
    let casted = cast_scalar(&value, target)?;
    Ok(Typed {
        value: casted,
        ty: target.clone(),
    })
}

fn eval_construct(
    env: &mut Env,
    scope: &Scope,
    name: &Ident,
    args: &[TypeRef],
    variant: &Ident,
    fields: &[(Ident, ScalarExpr)],
    depth: u32,
) -> Result<Typed> {
    let inst = env.lookup_sum(name, args)?;
    let Some(index) = inst.variants.iter().position(|item| &item.name == variant) else {
        return Err(type_err(format!("unknown variant `{name}::{variant}`")));
    };
    let spec = inst.variants[index].clone();
    let mut provided = BTreeMap::new();
    for (field, expr) in fields {
        if provided.contains_key(field) {
            return Err(type_err(format!("duplicate field `{field}`")));
        }
        provided.insert(field.clone(), eval_scalar(env, scope, expr, depth)?);
    }
    let mut stored = Vec::with_capacity(spec.fields.len());
    for (field, ty) in &spec.fields {
        let Some(got) = provided.remove(field) else {
            return Err(type_err(format!("missing field `{field}`")));
        };
        if &got.ty != ty {
            return Err(type_err(format!("field `{field}` has the wrong type")));
        }
        stored.push(got.value);
    }
    if let Some((extra, _)) = provided.iter().next() {
        return Err(type_err(format!("unknown field `{extra}`")));
    }
    let value = Value::Sum {
        type_id: inst.type_id,
        variant_ord: index as u32,
        fields: stored.into(),
    };
    check_nesting(&value)?;
    let typed = Typed {
        value,
        ty: applied(name.clone(), args),
    };
    if let Some(constraint) = &inst.constraint {
        run_constraint(env, name, constraint, typed.clone(), depth)?;
    }
    Ok(typed)
}

fn eval_case_scalar(
    env: &mut Env,
    scope: &Scope,
    scrutinee: &ScalarExpr,
    arms: &[CaseArm],
    depth: u32,
) -> Result<Typed> {
    let scrutinee = eval_scalar(env, scope, scrutinee, depth)?;
    ensure_matchable(env, &scrutinee.ty)?;
    let Some((index, binders)) = select_arm(env, scope, &scrutinee, arms, depth)? else {
        return Err(Error::new(
            ErrorKind::Internal("case fell through"),
            "CASE matched no arm",
        ));
    };
    let arm_scope = scope.with_binders(binders);
    match &arms[index].body {
        CaseBody::Scalar(expr) => eval_scalar(env, &arm_scope, expr, depth),
        CaseBody::Bool(_) => Err(type_err("scalar CASE arm has a boolean body")),
    }
}

fn eval_bool(env: &mut Env, scope: &Scope, expr: &BoolExpr, depth: u32) -> Result<bool> {
    let depth = deepen(depth)?;
    match expr {
        BoolExpr::Lit(value) => Ok(*value),
        BoolExpr::Not(inner) => Ok(!eval_bool(env, scope, inner, depth)?),
        BoolExpr::And(left, right) => {
            if !eval_bool(env, scope, left, depth)? {
                return Ok(false);
            }
            eval_bool(env, scope, right, depth)
        }
        BoolExpr::Or(left, right) => {
            if eval_bool(env, scope, left, depth)? {
                return Ok(true);
            }
            eval_bool(env, scope, right, depth)
        }
        BoolExpr::Cmp(left, op, right) => {
            let left = eval_scalar(env, scope, left, depth)?;
            let right = eval_scalar(env, scope, right, depth)?;
            let order = cmp_value(env, &left.ty, &left.value, &right.ty, &right.value)?;
            Ok(apply_cmp(*op, order))
        }
        BoolExpr::RelCmp(left, op, right) if scope.local => {
            let _ = (left, op, right);
            Err(type_err("a type constraint cannot reference a relation"))
        }
        BoolExpr::Exists(_) if scope.local => {
            Err(type_err("a type constraint cannot reference a relation"))
        }
        BoolExpr::RelCmp(left, op, right) => {
            let left = eval_rel(env, left, depth)?;
            let right = eval_rel(env, right, depth)?;
            eval_relcmp(&left, *op, &right)
        }
        BoolExpr::Exists(inner) => Ok(!eval_rel(env, inner, depth)?.is_empty()),
        BoolExpr::Is {
            scrutinee,
            ty,
            args,
            variant,
        } => eval_is(env, scope, scrutinee, ty, args, variant, depth),
        BoolExpr::Case { scrutinee, arms } => {
            let scrutinee = eval_scalar(env, scope, scrutinee, depth)?;
            ensure_matchable(env, &scrutinee.ty)?;
            let Some((index, binders)) = select_arm(env, scope, &scrutinee, arms, depth)? else {
                return Err(Error::new(
                    ErrorKind::Internal("case fell through"),
                    "CASE matched no arm",
                ));
            };
            let arm_scope = scope.with_binders(binders);
            match &arms[index].body {
                CaseBody::Bool(expr) => eval_bool(env, &arm_scope, expr, depth),
                CaseBody::Scalar(_) => Err(type_err("boolean CASE arm has a scalar body")),
            }
        }
    }
}

fn eval_is(
    env: &mut Env,
    scope: &Scope,
    scrutinee: &ScalarExpr,
    name: &Ident,
    args: &[TypeRef],
    variant: &Ident,
    depth: u32,
) -> Result<bool> {
    let scrutinee = eval_scalar(env, scope, scrutinee, depth)?;
    let TypeRef::Named {
        name: actual,
        args: actual_args,
    } = &scrutinee.ty
    else {
        return Err(type_err("IS expects a sum"));
    };
    if !matches!(env.decls.get(actual), Some(Decl::Sum(_))) {
        return Err(type_err("IS expects a sum"));
    }
    if actual != name {
        return Err(type_err("IS type does not match the scrutinee"));
    }
    if !args.is_empty() && args != actual_args.as_slice() {
        return Err(type_err("IS type arguments do not match the scrutinee"));
    }
    let inst = env
        .inst
        .get(&scrutinee.ty)
        .cloned()
        .ok_or_else(|| type_err(format!("`{actual}` is not instantiated")))?;
    let Some(index) = inst.variants.iter().position(|item| &item.name == variant) else {
        return Err(type_err(format!("unknown variant `{name}::{variant}`")));
    };
    let Value::Sum {
        type_id,
        variant_ord,
        ..
    } = scrutinee.value
    else {
        return Err(type_err("sum value does not match its type"));
    };
    if type_id != inst.type_id {
        return Err(type_err("sum value does not match its type"));
    }
    Ok(variant_ord == index as u32)
}

fn select_arm(
    env: &mut Env,
    scope: &Scope,
    scrutinee: &Typed,
    arms: &[CaseArm],
    depth: u32,
) -> Result<Option<(usize, BTreeMap<Ident, Typed>)>> {
    for (index, arm) in arms.iter().enumerate() {
        let Some(binders) =
            match_pattern(env, scope, &scrutinee.ty, &scrutinee.value, &arm.pattern)?
        else {
            continue;
        };
        if let Some(guard) = &arm.guard {
            let guard_scope = scope.with_binders(binders.clone());
            if !eval_bool(env, &guard_scope, guard, depth)? {
                continue;
            }
        }
        return Ok(Some((index, binders)));
    }
    Ok(None)
}

fn match_pattern(
    env: &Env,
    scope: &Scope,
    ty: &TypeRef,
    value: &Value,
    pat: &Pattern,
) -> Result<Option<BTreeMap<Ident, Typed>>> {
    match pat {
        Pattern::Wild => Ok(Some(BTreeMap::new())),
        Pattern::Bind(name) => {
            let mut binders = BTreeMap::new();
            bind_name(
                scope,
                &mut binders,
                name,
                Typed {
                    value: value.clone(),
                    ty: ty.clone(),
                },
            )?;
            Ok(Some(binders))
        }
        Pattern::Variant {
            ty: name,
            args,
            variant,
            fields,
        } => match_variant(env, scope, ty, value, (name, args, variant, fields)),
        Pattern::Tuple(fields) => match_tuple_pat(env, scope, ty, value, fields),
    }
}

fn match_variant(
    env: &Env,
    scope: &Scope,
    ty: &TypeRef,
    value: &Value,
    pattern: (&Ident, &[TypeRef], &Ident, &[FieldPat]),
) -> Result<Option<BTreeMap<Ident, Typed>>> {
    let (name, args, variant, fields) = pattern;
    let TypeRef::Named {
        name: actual,
        args: actual_args,
    } = ty
    else {
        return Err(type_err("variant pattern expects a sum"));
    };
    if actual != name {
        return Err(type_err("pattern type does not match the scrutinee"));
    }
    if !args.is_empty() && args != actual_args.as_slice() {
        return Err(type_err(
            "pattern type arguments do not match the scrutinee",
        ));
    }
    let inst = env
        .inst
        .get(ty)
        .ok_or_else(|| type_err(format!("`{actual}` is not instantiated")))?;
    let Value::Sum {
        type_id,
        variant_ord,
        fields: values,
    } = value
    else {
        return Err(type_err("sum value does not match its type"));
    };
    if *type_id != inst.type_id {
        return Err(type_err("sum value does not match its type"));
    }
    let Some(index) = inst.variants.iter().position(|item| &item.name == variant) else {
        return Err(type_err(format!("unknown variant `{name}::{variant}`")));
    };
    check_field_pats(&inst.variants[index], fields)?;
    if *variant_ord != index as u32 {
        return Ok(None);
    }
    let spec = inst.variants[index].clone();
    let mut binders = BTreeMap::new();
    for field in fields {
        let Some(pos) = spec
            .fields
            .iter()
            .position(|(item, _)| item == &field.field)
        else {
            return Err(internal("pattern field"));
        };
        let matched = match_field(
            env,
            scope,
            &spec.fields[pos].1,
            &values[pos],
            field,
            &mut binders,
        )?;
        if !matched {
            return Ok(None);
        }
    }
    Ok(Some(binders))
}

fn match_tuple_pat(
    env: &Env,
    scope: &Scope,
    ty: &TypeRef,
    value: &Value,
    fields: &[FieldPat],
) -> Result<Option<BTreeMap<Ident, Typed>>> {
    let TypeRef::Tuple(heading) = ty else {
        return Err(type_err("tuple pattern expects a tuple"));
    };
    let Value::Tuple(tuple) = value else {
        return Err(type_err("tuple value does not match its type"));
    };
    let mut seen = BTreeSet::new();
    let mut binders = BTreeMap::new();
    for field in fields {
        if !seen.insert(&field.field) {
            return Err(type_err(format!("field `{}` is listed twice", field.field)));
        }
        let Some(attr) = heading.get(&field.field) else {
            return Err(type_err(format!("unknown field `{}`", field.field)));
        };
        let Some(slot_value) = tuple.values().get(attr.ordinal as usize) else {
            return Err(internal("tuple shorter than its heading"));
        };
        let matched = match_field(env, scope, &attr.ty, slot_value, field, &mut binders)?;
        if !matched {
            return Ok(None);
        }
    }
    Ok(Some(binders))
}

fn match_field(
    env: &Env,
    scope: &Scope,
    ty: &TypeRef,
    value: &Value,
    field: &FieldPat,
    binders: &mut BTreeMap<Ident, Typed>,
) -> Result<bool> {
    let owned;
    let pat = match &field.pat {
        Some(pat) => pat.as_ref(),
        None => {
            owned = Pattern::Bind(field.field.clone());
            &owned
        }
    };
    let Some(extra) = match_pattern(env, scope, ty, value, pat)? else {
        return Ok(false);
    };
    for (name, typed) in extra {
        bind_name(scope, binders, &name, typed)?;
    }
    Ok(true)
}

fn check_field_pats(spec: &VariantDef, fields: &[FieldPat]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for field in fields {
        if !seen.insert(&field.field) {
            return Err(type_err(format!("field `{}` is listed twice", field.field)));
        }
        if !spec.fields.iter().any(|(name, _)| name == &field.field) {
            return Err(type_err(format!("unknown field `{}`", field.field)));
        }
    }
    Ok(())
}

fn bind_name(
    scope: &Scope,
    binders: &mut BTreeMap<Ident, Typed>,
    name: &Ident,
    typed: Typed,
) -> Result<()> {
    let in_row = scope
        .row
        .is_some_and(|(heading, _)| heading.get(name).is_some());
    if in_row || scope.binders.contains_key(name) || binders.contains_key(name) {
        return Err(type_err(format!("binder `{name}` is already in scope")));
    }
    binders.insert(name.clone(), typed);
    Ok(())
}

fn ensure_matchable(env: &mut Env, ty: &TypeRef) -> Result<()> {
    match ty {
        TypeRef::Tuple(_) => Ok(()),
        TypeRef::Named { name, args } => match env.decls.get(name) {
            Some(Decl::Sum(_)) => {
                env.lookup_sum(name, args)?;
                Ok(())
            }
            Some(Decl::Possrep(_)) => Err(type_err("CASE does not match a possrep; use THE")),
            None => Err(type_err("CASE scrutinee must be a sum or a tuple")),
        },
        _ => Err(type_err("CASE scrutinee must be a sum or a tuple")),
    }
}

fn infer_scalar(env: &mut Env, types: &Types, expr: &ScalarExpr) -> Result<TypeRef> {
    match expr {
        ScalarExpr::Attr { qualifier, name } => {
            if qualifier.is_some() {
                return Err(unsupported("qualified attribute"));
            }
            if let Some(ty) = types.binders.get(name) {
                return Ok(ty.clone());
            }
            types
                .heading
                .get(name)
                .map(|attr| attr.ty.clone())
                .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))
        }
        ScalarExpr::Lit(lit) => Ok(eval_lit(lit).ty),
        ScalarExpr::ParamPos(index) => {
            let value = env
                .params
                .get(*index as usize)
                .ok_or_else(|| type_err(format!("parameter ${} is not bound", index + 1)))?;
            type_of_value(env, value)
        }
        ScalarExpr::ParamNamed(_) => Err(unsupported("named parameter")),
        ScalarExpr::Selector { ty, arg } => {
            let decl = env.possrep(ty)?;
            let arg_ty = infer_scalar(env, types, arg)?;
            if arg_ty != decl.rep {
                return Err(type_err(format!(
                    "selector `{ty}` expects its representation"
                )));
            }
            Ok(TypeRef::named(ty.clone()))
        }
        ScalarExpr::The(arg) => {
            let arg_ty = infer_scalar(env, types, arg)?;
            let TypeRef::Named { name, args } = &arg_ty else {
                return Err(type_err("THE expects a possrep"));
            };
            if !args.is_empty() {
                return Err(type_err("THE expects a possrep"));
            }
            Ok(env.possrep(name)?.rep)
        }
        ScalarExpr::Cast { expr, ty } => {
            let source = infer_scalar(env, types, expr)?;
            if !castable(env, &source, ty) {
                return Err(type_err("cast is not exact"));
            }
            Ok(ty.clone())
        }
        ScalarExpr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => {
            let ty = infer_scalar(env, types, expr)?;
            if !is_numeric(&ty) {
                return Err(type_err("unary minus expects Int or Dec"));
            }
            Ok(ty)
        }
        ScalarExpr::Binary { op, left, right } => {
            let left = infer_scalar(env, types, left)?;
            let right = infer_scalar(env, types, right)?;
            infer_binary(*op, &left, &right)
        }
        ScalarExpr::If { cond, then_, else_ } => {
            infer_bool(env, types, cond)?;
            let then_ty = infer_scalar(env, types, then_)?;
            let else_ty = infer_scalar(env, types, else_)?;
            if then_ty != else_ty {
                return Err(type_err("IF branches have different types"));
            }
            Ok(then_ty)
        }
        ScalarExpr::Construct {
            ty,
            args,
            variant,
            fields,
        } => {
            let inst = env.lookup_sum(ty, args)?;
            let Some(spec) = inst.variants.iter().find(|item| &item.name == variant) else {
                return Err(type_err(format!("unknown variant `{ty}::{variant}`")));
            };
            let spec = spec.clone();
            let mut seen = BTreeSet::new();
            for (field, expr) in fields {
                if !seen.insert(field) {
                    return Err(type_err(format!("duplicate field `{field}`")));
                }
                let Some((_, expected)) = spec.fields.iter().find(|(name, _)| name == field) else {
                    return Err(type_err(format!("unknown field `{field}`")));
                };
                let got = infer_scalar(env, types, expr)?;
                if &got != expected {
                    return Err(type_err(format!("field `{field}` has the wrong type")));
                }
            }
            if seen.len() != spec.fields.len() {
                return Err(type_err(format!("missing field on `{ty}::{variant}`")));
            }
            Ok(applied(ty.clone(), args))
        }
        ScalarExpr::Case { scrutinee, arms } => infer_case(env, types, scrutinee, arms, true),
    }
}

fn infer_bool(env: &mut Env, types: &Types, expr: &BoolExpr) -> Result<()> {
    match expr {
        BoolExpr::Lit(_) => Ok(()),
        BoolExpr::Not(inner) => infer_bool(env, types, inner),
        BoolExpr::And(left, right) | BoolExpr::Or(left, right) => {
            infer_bool(env, types, left)?;
            infer_bool(env, types, right)
        }
        BoolExpr::Cmp(left, _, right) => {
            let left = infer_scalar(env, types, left)?;
            let right = infer_scalar(env, types, right)?;
            if left != right {
                return Err(type_err("comparison operands have different types"));
            }
            Ok(())
        }
        BoolExpr::RelCmp(_, _, _) | BoolExpr::Exists(_) => Ok(()),
        BoolExpr::Is {
            scrutinee,
            ty,
            args,
            variant,
        } => {
            let actual = infer_scalar(env, types, scrutinee)?;
            let TypeRef::Named {
                name,
                args: actual_args,
            } = &actual
            else {
                return Err(type_err("IS expects a sum"));
            };
            if !matches!(env.decls.get(name), Some(Decl::Sum(_))) || name != ty {
                return Err(type_err("IS expects a sum"));
            }
            if !args.is_empty() && args != actual_args.as_slice() {
                return Err(type_err("IS type arguments do not match the scrutinee"));
            }
            let inst = env.lookup_sum(name, actual_args)?;
            if !inst.variants.iter().any(|item| &item.name == variant) {
                return Err(type_err(format!("unknown variant `{ty}::{variant}`")));
            }
            Ok(())
        }
        BoolExpr::Case { scrutinee, arms } => {
            infer_case(env, types, scrutinee, arms, false)?;
            Ok(())
        }
    }
}

fn infer_case(
    env: &mut Env,
    types: &Types,
    scrutinee: &ScalarExpr,
    arms: &[CaseArm],
    scalar: bool,
) -> Result<TypeRef> {
    let scrutinee_ty = infer_scalar(env, types, scrutinee)?;
    ensure_matchable(env, &scrutinee_ty)?;
    let mut result: Option<TypeRef> = None;
    if arms.is_empty() {
        return Err(type_err("CASE needs an arm"));
    }
    for arm in arms {
        let extra = infer_binders(env, types, &scrutinee_ty, &arm.pattern)?;
        let merged = merge_types(types, extra)?;
        let arm_types = Types {
            heading: types.heading,
            binders: &merged,
        };
        if let Some(guard) = &arm.guard {
            infer_bool(env, &arm_types, guard)?;
        }
        let arm_ty = match &arm.body {
            CaseBody::Scalar(expr) if scalar => infer_scalar(env, &arm_types, expr)?,
            CaseBody::Bool(expr) if !scalar => {
                infer_bool(env, &arm_types, expr)?;
                builtin("Bool")
            }
            CaseBody::Scalar(_) => {
                return Err(type_err("boolean CASE arm has a scalar body"));
            }
            CaseBody::Bool(_) => return Err(type_err("scalar CASE arm has a boolean body")),
        };
        if let Some(previous) = &result {
            if previous != &arm_ty {
                return Err(type_err("CASE arms have different types"));
            }
        } else {
            result = Some(arm_ty);
        }
    }
    result.ok_or_else(|| type_err("CASE needs an arm"))
}

fn infer_binders(
    env: &mut Env,
    types: &Types,
    ty: &TypeRef,
    pat: &Pattern,
) -> Result<BTreeMap<Ident, TypeRef>> {
    match pat {
        Pattern::Wild => Ok(BTreeMap::new()),
        Pattern::Bind(name) => {
            let mut binders = BTreeMap::new();
            bind_type(types, &mut binders, name, ty.clone())?;
            Ok(binders)
        }
        Pattern::Variant {
            ty: name,
            args,
            variant,
            fields,
        } => {
            let TypeRef::Named {
                name: actual,
                args: actual_args,
            } = ty
            else {
                return Err(type_err("variant pattern expects a sum"));
            };
            if actual != name {
                return Err(type_err("pattern type does not match the scrutinee"));
            }
            if !args.is_empty() && args != actual_args.as_slice() {
                return Err(type_err(
                    "pattern type arguments do not match the scrutinee",
                ));
            }
            let inst = env
                .inst
                .get(ty)
                .cloned()
                .ok_or_else(|| type_err(format!("`{actual}` is not instantiated")))?;
            let Some(spec) = inst.variants.iter().find(|item| &item.name == variant) else {
                return Err(type_err(format!("unknown variant `{name}::{variant}`")));
            };
            check_field_pats(spec, fields)?;
            let mut binders = BTreeMap::new();
            for field in fields {
                let Some((_, field_ty)) = spec.fields.iter().find(|(item, _)| item == &field.field)
                else {
                    return Err(internal("pattern field"));
                };
                let extra = infer_field(env, types, field_ty, field)?;
                for (binder, binder_ty) in extra {
                    bind_type(types, &mut binders, &binder, binder_ty)?;
                }
            }
            Ok(binders)
        }
        Pattern::Tuple(fields) => {
            let TypeRef::Tuple(heading) = ty else {
                return Err(type_err("tuple pattern expects a tuple"));
            };
            let mut seen = BTreeSet::new();
            let mut binders = BTreeMap::new();
            for field in fields {
                if !seen.insert(&field.field) {
                    return Err(type_err(format!("field `{}` is listed twice", field.field)));
                }
                let Some(attr) = heading.get(&field.field) else {
                    return Err(type_err(format!("unknown field `{}`", field.field)));
                };
                let extra = infer_field(env, types, &attr.ty, field)?;
                for (binder, binder_ty) in extra {
                    bind_type(types, &mut binders, &binder, binder_ty)?;
                }
            }
            Ok(binders)
        }
    }
}

fn infer_field(
    env: &mut Env,
    types: &Types,
    ty: &TypeRef,
    field: &FieldPat,
) -> Result<BTreeMap<Ident, TypeRef>> {
    let owned;
    let pat = match &field.pat {
        Some(pat) => pat.as_ref(),
        None => {
            owned = Pattern::Bind(field.field.clone());
            &owned
        }
    };
    infer_binders(env, types, ty, pat)
}

fn bind_type(
    types: &Types,
    binders: &mut BTreeMap<Ident, TypeRef>,
    name: &Ident,
    ty: TypeRef,
) -> Result<()> {
    if types.heading.get(name).is_some()
        || types.binders.contains_key(name)
        || binders.contains_key(name)
    {
        return Err(type_err(format!("binder `{name}` is already in scope")));
    }
    binders.insert(name.clone(), ty);
    Ok(())
}

fn merge_types(types: &Types, extra: BTreeMap<Ident, TypeRef>) -> Result<BTreeMap<Ident, TypeRef>> {
    let mut merged = types.binders.clone();
    for (name, ty) in extra {
        if merged.contains_key(&name) || types.heading.get(&name).is_some() {
            return Err(type_err(format!("binder `{name}` is already in scope")));
        }
        merged.insert(name, ty);
    }
    Ok(merged)
}

fn eval_relcmp(left: &RelationValue, op: RelCmpOp, right: &RelationValue) -> Result<bool> {
    if left.heading() != right.heading() {
        return Err(type_err(
            "relation comparison operands have different headings",
        ));
    }
    let equal = left == right;
    let subset = relation_subset(left, right)?;
    let superset = relation_subset(right, left)?;
    Ok(match op {
        RelCmpOp::Eq => equal,
        RelCmpOp::Ne => !equal,
        RelCmpOp::SubsetEq => subset,
        RelCmpOp::Subset => subset && !equal,
        RelCmpOp::SupersetEq => superset,
        RelCmpOp::Superset => superset && !equal,
    })
}

fn relation_subset(left: &RelationValue, right: &RelationValue) -> Result<bool> {
    for tuple in left.iter() {
        let mut found = false;
        for other in right.iter() {
            let aligned = align_tuple(right.heading(), other, left.heading())?;
            if &aligned == tuple {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}

fn cmp_value(
    env: &Env,
    left_ty: &TypeRef,
    left: &Value,
    right_ty: &TypeRef,
    right: &Value,
) -> Result<Ordering> {
    if left_ty != right_ty {
        return Err(type_err("comparison operands have different types"));
    }
    cmp_same(env, left_ty, left, right_ty, right)
}

fn cmp_same(
    env: &Env,
    left_ty: &TypeRef,
    left: &Value,
    right_ty: &TypeRef,
    right: &Value,
) -> Result<Ordering> {
    match (left_ty, left, right) {
        (TypeRef::Named { name, args }, Value::Bool(a), Value::Bool(b))
            if args.is_empty() && name.as_str() == "Bool" =>
        {
            Ok(a.cmp(b))
        }
        (TypeRef::Named { name, args }, Value::Int(a), Value::Int(b))
            if args.is_empty() && name.as_str() == "Int" =>
        {
            Ok(a.cmp(b))
        }
        (TypeRef::Named { name, args }, Value::Text(a), Value::Text(b))
            if args.is_empty() && name.as_str() == "Text" =>
        {
            Ok(a.cmp(b))
        }
        (TypeRef::Named { name, args }, Value::Bytes(a), Value::Bytes(b))
            if args.is_empty() && name.as_str() == "Bytes" =>
        {
            Ok(a.cmp(b))
        }
        (
            TypeRef::Dec { precision, scale },
            Value::Dec {
                minor: left_minor,
                precision: left_precision,
                scale: left_scale,
            },
            Value::Dec {
                minor: right_minor,
                precision: right_precision,
                scale: right_scale,
            },
        ) if left_precision == precision
            && right_precision == precision
            && left_scale == scale
            && right_scale == scale =>
        {
            Ok(left_minor.cmp(right_minor))
        }
        (TypeRef::Tuple(left_heading), Value::Tuple(left), Value::Tuple(right)) => {
            let TypeRef::Tuple(right_heading) = right_ty else {
                return Err(internal("tuple type"));
            };
            cmp_tuples(env, left_heading, left, right_heading, right)
        }
        (TypeRef::Relation(expected), Value::Relation(left), Value::Relation(right)) => {
            if left.heading() != expected || right.heading() != expected {
                return Err(type_err("relation value does not match its type"));
            }
            Ok(left.cmp(right))
        }
        (
            TypeRef::Named { name, args },
            Value::Nominal {
                type_id: left_id,
                rep: left_rep,
            },
            Value::Nominal {
                type_id: right_id,
                rep: right_rep,
            },
        ) if args.is_empty() => cmp_nominal(env, name, *left_id, left_rep, *right_id, right_rep),
        (TypeRef::Named { .. }, Value::Sum { .. }, Value::Sum { .. }) => {
            cmp_sums(env, left_ty, left, right)
        }
        _ => Err(type_err("value does not match its type")),
    }
}

fn cmp_tuples(
    env: &Env,
    left_h: &Heading,
    left: &Tuple,
    right_h: &Heading,
    right: &Tuple,
) -> Result<Ordering> {
    let mut names: Vec<&Ident> = left_h.attrs().iter().map(|attr| &attr.name).collect();
    names.sort();
    for name in names {
        let left_ty = attr_ty(left_h, name)?;
        let right_ty = attr_ty(right_h, name)?;
        let order = cmp_value(
            env,
            left_ty,
            slot(left_h, left, name)?,
            right_ty,
            slot(right_h, right, name)?,
        )?;
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

fn cmp_nominal(
    env: &Env,
    name: &Ident,
    left_id: u32,
    left: &Value,
    right_id: u32,
    right: &Value,
) -> Result<Ordering> {
    let decl = match env.decls.get(name) {
        Some(Decl::Possrep(decl)) => decl,
        _ => return Err(type_err("value does not match its type")),
    };
    if left_id != decl.type_id || right_id != decl.type_id {
        return Err(type_err("possrep value does not match its type"));
    }
    cmp_value(env, &decl.rep, left, &decl.rep, right)
}

fn cmp_sums(env: &Env, ty: &TypeRef, left: &Value, right: &Value) -> Result<Ordering> {
    let inst = env
        .inst
        .get(ty)
        .ok_or_else(|| type_err("sum type is not instantiated"))?;
    let Value::Sum {
        type_id: left_id,
        variant_ord: left_ord,
        fields: left_fields,
    } = left
    else {
        return Err(type_err("sum value does not match its type"));
    };
    let Value::Sum {
        type_id: right_id,
        variant_ord: right_ord,
        fields: right_fields,
    } = right
    else {
        return Err(type_err("sum value does not match its type"));
    };
    if *left_id != inst.type_id || *right_id != inst.type_id {
        return Err(type_err("sum value does not match its type"));
    }
    let order = left_ord.cmp(right_ord);
    if order != Ordering::Equal {
        return Ok(order);
    }
    let Some(spec) = inst.variants.get(*left_ord as usize) else {
        return Err(type_err("variant ordinal is not defined"));
    };
    if left_fields.len() != spec.fields.len() || right_fields.len() != spec.fields.len() {
        return Err(type_err("sum value does not match its type"));
    }
    for (index, (_, field_ty)) in spec.fields.iter().enumerate() {
        let order = cmp_value(
            env,
            field_ty,
            &left_fields[index],
            field_ty,
            &right_fields[index],
        )?;
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

fn apply_cmp(op: CmpOp, order: Ordering) -> bool {
    match op {
        CmpOp::Eq => order == Ordering::Equal,
        CmpOp::Ne => order != Ordering::Equal,
        CmpOp::Lt => order == Ordering::Less,
        CmpOp::Le => order != Ordering::Greater,
        CmpOp::Gt => order == Ordering::Greater,
        CmpOp::Ge => order != Ordering::Less,
    }
}

fn eval_unary(op: &UnaryOp, typed: Typed) -> Result<Typed> {
    let UnaryOp::Neg = op;
    let value = match typed.value {
        Value::Int(value) => Value::Int(
            value
                .checked_neg()
                .ok_or_else(|| arith("integer overflow"))?,
        ),
        Value::Dec {
            minor,
            precision,
            scale,
        } => {
            let minor = minor
                .checked_neg()
                .ok_or_else(|| arith("decimal overflow"))?;
            dec_value(minor, precision, scale)?
        }
        _ => return Err(type_err("unary minus expects Int or Dec")),
    };
    Ok(Typed {
        value,
        ty: typed.ty,
    })
}

fn eval_binary(op: BinOp, left: Typed, right: Typed) -> Result<Typed> {
    if left.ty != right.ty {
        return Err(type_err("arithmetic operands have different types"));
    }
    let value = match op {
        BinOp::Concat => match (&left.value, &right.value) {
            (Value::Text(left), Value::Text(right)) => concat_text(left, right)?,
            _ => return Err(type_err("concatenation expects Text")),
        },
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => match (&left.value, &right.value) {
            (Value::Int(left_value), Value::Int(right_value)) => {
                Value::Int(int_arith(op, *left_value, *right_value)?)
            }
            (
                Value::Dec {
                    minor: left_minor,
                    precision,
                    scale,
                },
                Value::Dec {
                    minor: right_minor,
                    precision: right_precision,
                    scale: right_scale,
                },
            ) if precision == right_precision && scale == right_scale => {
                dec_arith(op, *left_minor, *right_minor, *precision, *scale)?
            }
            _ => return Err(type_err("arithmetic expects Int or Dec")),
        },
    };
    Ok(Typed { value, ty: left.ty })
}

fn infer_binary(op: BinOp, left: &TypeRef, right: &TypeRef) -> Result<TypeRef> {
    match op {
        BinOp::Concat => {
            if is_named(left, "Text") && is_named(right, "Text") {
                Ok(builtin("Text"))
            } else {
                Err(type_err("concatenation expects Text"))
            }
        }
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
            if is_named(left, "Int") && is_named(right, "Int") {
                Ok(builtin("Int"))
            } else if is_numeric(left) && left == right {
                Ok(left.clone())
            } else {
                Err(type_err("arithmetic expects Int or Dec"))
            }
        }
    }
}

fn int_arith(op: BinOp, left: i64, right: i64) -> Result<i64> {
    let value = match op {
        BinOp::Add => left.checked_add(right),
        BinOp::Sub => left.checked_sub(right),
        BinOp::Mul => left.checked_mul(right),
        BinOp::Div => {
            if right == 0 {
                return Err(arith("division by zero"));
            }
            left.checked_div(right)
        }
        BinOp::Concat => None,
    };
    value.ok_or_else(|| arith("integer overflow"))
}

fn dec_arith(op: BinOp, left: i128, right: i128, precision: u8, scale: u8) -> Result<Value> {
    let minor = match op {
        BinOp::Add => left
            .checked_add(right)
            .ok_or_else(|| arith("decimal overflow"))?,
        BinOp::Sub => left
            .checked_sub(right)
            .ok_or_else(|| arith("decimal overflow"))?,
        BinOp::Mul => {
            let product = left
                .checked_mul(right)
                .ok_or_else(|| arith("decimal overflow"))?;
            let factor = pow10(scale)?;
            if factor == 0 || product % factor != 0 {
                return Err(arith("decimal product does not fit the scale"));
            }
            product / factor
        }
        BinOp::Div => {
            if right == 0 {
                return Err(arith("division by zero"));
            }
            let numer = left
                .checked_mul(pow10(scale)?)
                .ok_or_else(|| arith("decimal overflow"))?;
            if numer % right != 0 {
                return Err(arith("inexact decimal division"));
            }
            numer / right
        }
        BinOp::Concat => return Err(internal("concat")),
    };
    dec_value(minor, precision, scale)
}

fn cast_scalar(value: &Typed, target: &TypeRef) -> Result<Value> {
    match (&value.value, target) {
        (Value::Int(int), TypeRef::Dec { precision, scale }) => {
            let minor = i128::from(*int)
                .checked_mul(pow10(*scale)?)
                .ok_or_else(|| arith("decimal overflow"))?;
            dec_value(minor, *precision, *scale)
        }
        (Value::Dec { minor, scale, .. }, TypeRef::Named { name, args })
            if args.is_empty() && name.as_str() == "Int" =>
        {
            let factor = pow10(*scale)?;
            if *minor % factor != 0 {
                return Err(arith("inexact decimal cast"));
            }
            let whole = i64::try_from(*minor / factor).map_err(|_| arith("integer overflow"))?;
            Ok(Value::Int(whole))
        }
        (
            Value::Dec {
                minor,
                scale: from_scale,
                ..
            },
            TypeRef::Dec { precision, scale },
        ) => {
            let minor = rescale(*minor, *from_scale, *scale)?;
            dec_value(minor, *precision, *scale)
        }
        _ => Err(type_err("cast is not exact")),
    }
}

fn castable(env: &Env, source: &TypeRef, target: &TypeRef) -> bool {
    if source == target {
        return true;
    }
    match (source, target) {
        (TypeRef::Named { name, args }, TypeRef::Dec { .. })
            if args.is_empty() && name.as_str() == "Int" =>
        {
            true
        }
        (TypeRef::Dec { .. }, TypeRef::Named { name, args })
            if args.is_empty() && name.as_str() == "Int" =>
        {
            true
        }
        (TypeRef::Dec { .. }, TypeRef::Dec { .. }) => true,
        (_, TypeRef::Named { name, args }) if args.is_empty() => match env.decls.get(name) {
            Some(Decl::Possrep(decl)) => &decl.rep == source,
            _ => false,
        },
        _ => false,
    }
}

fn run_constraint(
    env: &mut Env,
    name: &Ident,
    constraint: &BoolExpr,
    value: Typed,
    depth: u32,
) -> Result<()> {
    let mut binders = BTreeMap::new();
    binders.insert(Ident::builtin("value"), value);
    let scope = Scope {
        row: None,
        binders,
        local: true,
    };
    if eval_bool(env, &scope, constraint, depth)? {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::Constraint {
                name: name.as_str().to_owned(),
                kind: ConstraintKind::Type,
            },
            format!("type constraint `{name}` rejected the value"),
        ))
    }
}

fn type_of_value(env: &Env, value: &Value) -> Result<TypeRef> {
    match value {
        Value::Bool(_) => Ok(builtin("Bool")),
        Value::Int(_) => Ok(builtin("Int")),
        Value::Text(_) => Ok(builtin("Text")),
        Value::Bytes(_) => Ok(builtin("Bytes")),
        Value::Dec {
            precision, scale, ..
        } => TypeRef::dec(*precision, *scale),
        Value::Nominal { type_id, .. } | Value::Sum { type_id, .. } => env
            .ids
            .get(type_id)
            .cloned()
            .ok_or_else(|| type_err("unknown type id")),
        Value::Tuple(_) => Err(type_err("a tuple parameter has no heading")),
        Value::Relation(_) => Err(type_err("a relation parameter has no heading")),
    }
}

fn type_binders(scope: &Scope) -> BTreeMap<Ident, TypeRef> {
    scope
        .binders
        .iter()
        .map(|(name, typed)| (name.clone(), typed.ty.clone()))
        .collect()
}

fn substitute(
    ty: &TypeRef,
    params: &[Ident],
    args: &[TypeRef],
    self_name: &Ident,
) -> Result<TypeRef> {
    match ty {
        TypeRef::Dec { .. } => Ok(ty.clone()),
        TypeRef::Tuple(heading) => Ok(TypeRef::Tuple(substitute_heading(
            heading, params, args, self_name,
        )?)),
        TypeRef::Relation(heading) => Ok(TypeRef::Relation(substitute_heading(
            heading, params, args, self_name,
        )?)),
        TypeRef::Named {
            name,
            args: ty_args,
        } => {
            if ty_args.is_empty()
                && let Some(index) = params.iter().position(|param| param == name)
            {
                return Ok(args[index].clone());
            }
            if name == self_name {
                if is_self_application(ty_args, params) {
                    return Ok(applied(self_name.clone(), args));
                }
                return Err(type_err(format!(
                    "`{self_name}` may only be applied to its own parameters"
                )));
            }
            let mut substituted = Vec::with_capacity(ty_args.len());
            for arg in ty_args {
                substituted.push(substitute(arg, params, args, self_name)?);
            }
            Ok(TypeRef::Named {
                name: name.clone(),
                args: substituted,
            })
        }
    }
}

fn substitute_heading(
    heading: &Heading,
    params: &[Ident],
    args: &[TypeRef],
    self_name: &Ident,
) -> Result<Heading> {
    let mut attrs = Vec::with_capacity(heading.len());
    for attr in heading.attrs() {
        attrs.push((
            attr.name.clone(),
            substitute(&attr.ty, params, args, self_name)?,
        ));
    }
    Heading::try_new(attrs)
}

fn substitute_variant(
    variant: &VariantDef,
    params: &[Ident],
    args: &[TypeRef],
    self_name: &Ident,
) -> Result<VariantDef> {
    let mut fields = Vec::with_capacity(variant.fields.len());
    for (name, ty) in &variant.fields {
        fields.push((name.clone(), substitute(ty, params, args, self_name)?));
    }
    Ok(VariantDef {
        name: variant.name.clone(),
        fields,
    })
}

fn is_self_application(args: &[TypeRef], params: &[Ident]) -> bool {
    args.len() == params.len()
        && args.iter().zip(params).all(|(arg, param)| {
            matches!(arg, TypeRef::Named { name, args } if args.is_empty() && name == param)
        })
}

fn applied(name: Ident, args: &[TypeRef]) -> TypeRef {
    if args.is_empty() {
        TypeRef::named(name)
    } else {
        TypeRef::app(name, args.to_vec())
    }
}

fn app_depth(ty: &TypeRef) -> u32 {
    match ty {
        TypeRef::Named { args, .. } if args.is_empty() => 0,
        TypeRef::Named { args, .. } => 1 + max_u32(args.iter().map(app_depth)),
        TypeRef::Relation(heading) | TypeRef::Tuple(heading) => {
            max_u32(heading.attrs().iter().map(|attr| app_depth(&attr.ty)))
        }
        TypeRef::Dec { .. } => 0,
    }
}

fn check_nesting(value: &Value) -> Result<()> {
    let nesting = value_depth(value);
    if nesting > MAX_VALUE_NESTING {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::Depth),
            format!("value is nested {nesting} deep; the maximum is {MAX_VALUE_NESTING}"),
        ));
    }
    Ok(())
}

fn value_depth(value: &Value) -> u32 {
    match value {
        Value::Bool(_)
        | Value::Int(_)
        | Value::Dec { .. }
        | Value::Text(_)
        | Value::Bytes(_)
        | Value::Nominal { .. } => 0,
        Value::Tuple(tuple) => 1 + max_u32(tuple.values().iter().map(value_depth)),
        Value::Relation(relation) => {
            1 + max_u32(
                relation
                    .iter()
                    .flat_map(|tuple| tuple.values())
                    .map(value_depth),
            )
        }
        Value::Sum { fields, .. } => 1 + max_u32(fields.iter().map(value_depth)),
    }
}

fn max_u32(values: impl Iterator<Item = u32>) -> u32 {
    let mut max = 0;
    for value in values {
        if value > max {
            max = value;
        }
    }
    max
}

fn dec_value(minor: i128, precision: u8, scale: u8) -> Result<Value> {
    let _ = TypeRef::dec(precision, scale)?;
    let limit = pow10(precision)?;
    let magnitude = minor
        .checked_abs()
        .ok_or_else(|| arith("decimal overflow"))?;
    if magnitude >= limit {
        return Err(arith("decimal overflow"));
    }
    Ok(Value::Dec {
        minor,
        precision,
        scale,
    })
}

fn rescale(minor: i128, from: u8, to: u8) -> Result<i128> {
    if to >= from {
        minor
            .checked_mul(pow10(to - from)?)
            .ok_or_else(|| arith("decimal overflow"))
    } else {
        let factor = pow10(from - to)?;
        if minor % factor != 0 {
            return Err(arith("inexact decimal cast"));
        }
        Ok(minor / factor)
    }
}

fn pow10(scale: u8) -> Result<i128> {
    10i128.checked_pow(u32::from(scale)).ok_or_else(|| {
        Error::new(
            ErrorKind::Internal("dec scale"),
            "10^scale did not fit in i128",
        )
    })
}

fn concat_text(left: &str, right: &str) -> Result<Value> {
    let bytes = left.len().saturating_add(right.len());
    if bytes > MAX_TUPLE_BYTES {
        return Err(Error::new(
            ErrorKind::TupleTooLarge { bytes },
            format!("concatenation is {bytes} bytes; the tuple budget is {MAX_TUPLE_BYTES}"),
        ));
    }
    let mut text = String::with_capacity(bytes);
    text.push_str(left);
    text.push_str(right);
    Ok(Value::Text(text))
}

fn is_numeric(ty: &TypeRef) -> bool {
    match ty {
        TypeRef::Dec { .. } => true,
        TypeRef::Named { name, args } => args.is_empty() && name.as_str() == "Int",
        _ => false,
    }
}

fn is_named(ty: &TypeRef, expected: &str) -> bool {
    matches!(ty, TypeRef::Named { name, args } if args.is_empty() && name.as_str() == expected)
}

fn is_builtin(name: &Ident) -> bool {
    matches!(name.as_str(), "Bool" | "Int" | "Text" | "Bytes")
}

fn is_rep(ty: &TypeRef) -> bool {
    match ty {
        TypeRef::Dec { .. } => true,
        TypeRef::Named { name, args } if args.is_empty() => is_builtin(name),
        _ => false,
    }
}

fn builtin(name: &'static str) -> TypeRef {
    TypeRef::named(Ident::builtin(name))
}

fn shared_names(left: &Heading, right: &Heading) -> Vec<Ident> {
    left.attrs()
        .iter()
        .filter(|attr| right.get(&attr.name).is_some())
        .map(|attr| attr.name.clone())
        .collect()
}

fn check_shared_types(left: &Heading, right: &Heading) -> Result<()> {
    for attr in left.attrs() {
        if let Some(other) = right.get(&attr.name)
            && other.ty != attr.ty
        {
            return Err(type_err(format!(
                "join attribute `{}` has two types",
                attr.name
            )));
        }
    }
    Ok(())
}

fn joined_heading(left: &Heading, right: &Heading) -> Result<Heading> {
    let mut attrs = Vec::new();
    for attr in left.attrs() {
        attrs.push((attr.name.clone(), attr.ty.clone()));
    }
    for attr in right.attrs() {
        if left.get(&attr.name).is_none() {
            attrs.push((attr.name.clone(), attr.ty.clone()));
        }
    }
    Heading::try_new(attrs)
}

fn project_only(heading: &Heading, cols: &[Ident]) -> Result<Heading> {
    let mut seen = BTreeSet::new();
    let mut attrs = Vec::with_capacity(cols.len());
    for name in cols {
        if !seen.insert(name.clone()) {
            return Err(type_err(format!("duplicate attribute `{name}`")));
        }
        let attr = heading
            .get(name)
            .ok_or_else(|| type_err(format!("unknown attribute `{name}`")))?;
        attrs.push((name.clone(), attr.ty.clone()));
    }
    Heading::try_new(attrs)
}

fn project_all_but(heading: &Heading, cols: &[Ident]) -> Result<Heading> {
    let mut dropped = BTreeSet::new();
    for name in cols {
        if heading.get(name).is_none() {
            return Err(type_err(format!("unknown attribute `{name}`")));
        }
        if !dropped.insert(name.clone()) {
            return Err(type_err(format!("duplicate attribute `{name}`")));
        }
    }
    let attrs = heading
        .attrs()
        .iter()
        .filter(|attr| !dropped.contains(&attr.name))
        .map(|attr| (attr.name.clone(), attr.ty.clone()))
        .collect();
    Heading::try_new(attrs)
}

fn rename_heading(heading: &Heading, map: &[(Ident, Ident)]) -> Result<Heading> {
    let mut sources = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for (from, to) in map {
        if heading.get(from).is_none() {
            return Err(type_err(format!("unknown attribute `{from}`")));
        }
        if !sources.insert(from) {
            return Err(type_err(format!("attribute `{from}` is renamed twice")));
        }
        if !targets.insert(to) {
            return Err(type_err(format!("rename target `{to}` is repeated")));
        }
    }
    let mut attrs = Vec::with_capacity(heading.len());
    for attr in heading.attrs() {
        if let Some((_, to)) = map.iter().find(|(from, _)| from == &attr.name) {
            attrs.push(((*to).clone(), attr.ty.clone()));
        } else if targets.contains(&attr.name) {
            return Err(type_err(format!("rename target `{}` collides", attr.name)));
        } else {
            attrs.push((attr.name.clone(), attr.ty.clone()));
        }
    }
    Heading::try_new(attrs)
}

fn align_tuple(from: &Heading, tuple: &Tuple, to: &Heading) -> Result<Tuple> {
    let mut values = Vec::with_capacity(to.len());
    for attr in to.attrs() {
        values.push(slot(from, tuple, &attr.name)?.clone());
    }
    Ok(Tuple::new(values))
}

fn slot<'a>(heading: &Heading, tuple: &'a Tuple, name: &Ident) -> Result<&'a Value> {
    let attr = heading
        .get(name)
        .ok_or_else(|| internal("heading attribute"))?;
    tuple
        .values()
        .get(attr.ordinal as usize)
        .ok_or_else(|| internal("tuple shorter than its heading"))
}

fn attr_ty<'a>(heading: &'a Heading, name: &Ident) -> Result<&'a TypeRef> {
    heading
        .get(name)
        .map(|attr| &attr.ty)
        .ok_or_else(|| internal("heading attribute"))
}

fn deepen(depth: u32) -> Result<u32> {
    if depth >= MAX_EVAL_DEPTH {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::PlanNodes),
            format!("expression is nested {depth} deep"),
        ));
    }
    Ok(depth + 1)
}

fn type_err(message: impl Into<String>) -> Error {
    Error::type_error(message)
}

fn arith(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Arithmetic, message)
}

fn unsupported(what: &'static str) -> Error {
    Error::new(
        ErrorKind::Unsupported(what),
        format!("{what} is not implemented"),
    )
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

static NO_TYPES: LazyLock<BTreeMap<Ident, TypeRef>> = LazyLock::new(BTreeMap::new);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{
        AggFunc, AggItem, BinOp, BoolExpr, CaseArm, CaseBody, CmpOp, FieldPat, Pattern, RelCmpOp,
        RelExpr, ScalarExpr, Statement, UnaryOp, VariantDef,
    };
    use crate::builder::{
        self, attr, case_expr, construct, dee, dum, is_variant, lit_int, lit_text, param, rel,
        type_app, type_def, union_type,
    };
    use crate::error::{ConstraintKind, ErrorKind, LimitKind};

    fn ident(name: &str) -> Ident {
        Ident::new(name).expect(name)
    }

    fn rel_ints(names: &[&str], rows: &[Vec<i64>]) -> RelationValue {
        let heading = Heading::try_new(
            names
                .iter()
                .map(|name| (ident(name), builtin("Int")))
                .collect(),
        )
        .expect("heading");
        let tuples = rows
            .iter()
            .map(|row| Tuple::new(row.iter().copied().map(Value::Int).collect::<Vec<_>>()));
        RelationValue::try_new(heading, tuples).expect("relation")
    }

    fn text_int(names: &[&str], types: &[TypeRef], rows: &[Vec<Value>]) -> RelationValue {
        let heading = Heading::try_new(
            names
                .iter()
                .zip(types.iter())
                .map(|(name, ty)| (ident(name), ty.clone()))
                .collect(),
        )
        .expect("heading");
        let tuples = rows.iter().cloned().map(Tuple::new);
        RelationValue::try_new(heading, tuples).expect("relation")
    }

    fn cell(relation: &RelationValue, name: &str) -> Value {
        let tuple = relation.iter().next().expect("row");
        let attr = relation.heading().get(&ident(name)).expect("attribute");
        tuple.values()[attr.ordinal as usize].clone()
    }

    fn define(env: &mut Env, stmt: Statement) {
        let Statement::TypeDef(def) = stmt else {
            panic!("type definition");
        };
        env.define(&def).expect("define");
    }

    fn closed_value(env: &mut Env, expr: ScalarExpr) -> Result<Value> {
        let relation = interpret(env, &dee().extend("v", expr).finish().expect("extend"))?;
        Ok(cell(&relation, "v"))
    }

    fn div(left: ScalarExpr, right: ScalarExpr) -> ScalarExpr {
        ScalarExpr::Binary {
            op: BinOp::Div,
            left: Box::new(left),
            right: Box::new(right),
        }
    }

    fn cast(expr: ScalarExpr, ty: TypeRef) -> ScalarExpr {
        ScalarExpr::Cast {
            expr: Box::new(expr),
            ty,
        }
    }

    #[test]
    fn union_minus_dee_and_projection_to_nothing() {
        let mut env = Env::new();
        let rows = rel_ints(&["a"], &[vec![1], vec![2]]);
        env.insert_rel("R", rows.clone()).expect("R");
        let united =
            interpret(&mut env, &rel("R").union(rel("R")).finish().expect("union")).expect("eval");
        assert_eq!(united, rows);
        let cleared =
            interpret(&mut env, &rel("R").minus(rel("R")).finish().expect("minus")).expect("eval");
        assert!(cleared.is_empty());
        assert_eq!(cleared.heading(), rows.heading());
        let joined =
            interpret(&mut env, &rel("R").join(dee()).finish().expect("dee")).expect("eval");
        assert_eq!(joined, rows);
        let dummed =
            interpret(&mut env, &rel("R").join(dum()).finish().expect("dum")).expect("eval");
        assert!(dummed.is_empty());
        assert_eq!(dummed.heading(), rows.heading());
        let dee = interpret(
            &mut env,
            &rel("R")
                .project(Vec::<&str>::new())
                .finish()
                .expect("project"),
        )
        .expect("eval");
        assert_eq!(dee, interpret(&mut Env::new(), &RelExpr::Dee).expect("dee"));
        env.insert_rel("E", rel_ints(&["a"], &[])).expect("E");
        let dum = interpret(
            &mut env,
            &rel("E")
                .project(Vec::<&str>::new())
                .finish()
                .expect("project"),
        )
        .expect("eval");
        assert_eq!(dum, interpret(&mut Env::new(), &RelExpr::Dum).expect("dum"));
    }

    #[test]
    fn join_restrict_and_project_suppliers() {
        let mut env = Env::new();
        env.insert_rel(
            "S",
            text_int(
                &["sno", "city", "status"],
                &[builtin("Text"), builtin("Text"), builtin("Int")],
                &[
                    vec![
                        Value::Text("S1".into()),
                        Value::Text("London".into()),
                        Value::Int(20),
                    ],
                    vec![
                        Value::Text("S2".into()),
                        Value::Text("Paris".into()),
                        Value::Int(10),
                    ],
                    vec![
                        Value::Text("S3".into()),
                        Value::Text("London".into()),
                        Value::Int(30),
                    ],
                ],
            ),
        )
        .expect("S");
        env.insert_rel(
            "SP",
            text_int(
                &["sno", "qty"],
                &[builtin("Text"), builtin("Int")],
                &[
                    vec![Value::Text("S1".into()), Value::Int(300)],
                    vec![Value::Text("S1".into()), Value::Int(200)],
                    vec![Value::Text("S2".into()), Value::Int(100)],
                    vec![Value::Text("S4".into()), Value::Int(50)],
                ],
            ),
        )
        .expect("SP");
        let query = rel("S")
            .restrict(attr("status").expect("status").ge(lit_int(20)))
            .join(rel("SP"))
            .project(["sno", "qty"])
            .finish()
            .expect("query");
        let result = interpret(&mut env, &query).expect("eval");
        assert_eq!(
            result
                .heading()
                .attrs()
                .iter()
                .map(|attr| attr.name.as_str())
                .collect::<Vec<_>>(),
            ["sno", "qty"]
        );
        let expected = text_int(
            &["sno", "qty"],
            &[builtin("Text"), builtin("Int")],
            &[
                vec![Value::Text("S1".into()), Value::Int(200)],
                vec![Value::Text("S1".into()), Value::Int(300)],
            ],
        );
        assert_eq!(result, expected);
        let err = interpret(
            &mut env,
            &rel("S").times(rel("SP")).finish().expect("times"),
        )
        .expect_err("shared");
        assert!(matches!(err.kind, ErrorKind::Type));
    }

    #[test]
    fn extend_is_simultaneous_and_a_chain_sees_the_previous_name() {
        let mut env = Env::new();
        env.insert_rel(
            "S",
            text_int(
                &["city"],
                &[builtin("Text")],
                &[vec![Value::Text("London".into())]],
            ),
        )
        .expect("S");
        let sibling = rel("S")
            .extend_all(&[("a", lit_int(1)), ("b", attr("a").expect("a"))])
            .finish()
            .expect("extend");
        let err = interpret(&mut env, &sibling).expect_err("sibling");
        assert!(matches!(err.kind, ErrorKind::Type));
        let chained = rel("S")
            .extend("a", lit_int(1))
            .extend("b", attr("a").expect("a"))
            .finish()
            .expect("chain");
        let result = interpret(&mut env, &chained).expect("eval");
        assert_eq!(cell(&result, "b"), Value::Int(1));
        let both = rel("S")
            .extend_all(&[("a", lit_int(1)), ("b", attr("city").expect("city"))])
            .finish()
            .expect("both");
        let result = interpret(&mut env, &both).expect("eval");
        assert_eq!(cell(&result, "a"), Value::Int(1));
        assert_eq!(cell(&result, "b"), Value::Text("London".into()));
    }

    #[test]
    fn matching_partitions_and_rename_swaps() {
        let mut env = Env::new();
        env.insert_rel("R", rel_ints(&["a", "b"], &[vec![1, 2], vec![3, 4]]))
            .expect("R");
        env.insert_rel("S", rel_ints(&["a", "c"], &[vec![1, 9]]))
            .expect("S");
        let union = rel("R")
            .matching(rel("S"))
            .union(rel("R").not_matching(rel("S")))
            .finish()
            .expect("union");
        assert_eq!(
            interpret(&mut env, &union).expect("eval"),
            rel_ints(&["a", "b"], &[vec![1, 2], vec![3, 4]])
        );
        let overlap = rel("R")
            .matching(rel("S"))
            .intersect(rel("R").not_matching(rel("S")))
            .finish()
            .expect("overlap");
        assert!(interpret(&mut env, &overlap).expect("eval").is_empty());
        let swapped = RelExpr::Rename {
            input: Box::new(RelExpr::Var(ident("R"))),
            map: vec![(ident("a"), ident("b")), (ident("b"), ident("a"))],
        };
        let result = interpret(&mut env, &swapped).expect("rename");
        assert_eq!(result.heading().attrs()[0].name.as_str(), "b");
        assert_eq!(result.heading().attrs()[1].name.as_str(), "a");
        assert_eq!(result, rel_ints(&["a", "b"], &[vec![2, 1], vec![4, 3]]));
        let collapsed = interpret(
            &mut env,
            &rel("R").project(["a"]).finish().expect("project"),
        )
        .expect("eval");
        assert_eq!(collapsed.len(), 2);
    }

    #[test]
    fn with_binds_the_value_in_the_body() {
        let mut env = Env::new();
        env.insert_rel("S", rel_ints(&["a"], &[vec![1], vec![5]]))
            .expect("S");
        let query = rel("S")
            .with("t", rel("t").restrict(attr("a").expect("a").ge(lit_int(5))))
            .finish()
            .expect("with");
        let result = interpret(&mut env, &query).expect("eval");
        assert_eq!(result, rel_ints(&["a"], &[vec![5]]));
    }

    #[test]
    fn arithmetic_short_circuits_and_join_still_evaluates_both_sides() {
        let mut env = Env::new();
        let expr = ScalarExpr::If {
            cond: Box::new(BoolExpr::And(
                Box::new(BoolExpr::Lit(false)),
                Box::new(BoolExpr::Cmp(
                    div(lit_int(1), lit_int(0)),
                    CmpOp::Eq,
                    lit_int(1),
                )),
            )),
            then_: Box::new(lit_int(1)),
            else_: Box::new(lit_int(0)),
        };
        assert_eq!(closed_value(&mut env, expr).expect("skip"), Value::Int(0));
        let failing = ScalarExpr::If {
            cond: Box::new(BoolExpr::Or(
                Box::new(BoolExpr::Lit(false)),
                Box::new(BoolExpr::Cmp(
                    div(lit_int(1), lit_int(0)),
                    CmpOp::Eq,
                    lit_int(1),
                )),
            )),
            then_: Box::new(lit_int(1)),
            else_: Box::new(lit_int(0)),
        };
        assert!(matches!(
            closed_value(&mut env, failing).expect_err("div").kind,
            ErrorKind::Arithmetic
        ));
        assert!(matches!(
            closed_value(
                &mut env,
                ScalarExpr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(lit_int(i64::MIN)),
                },
            )
            .expect_err("neg")
            .kind,
            ErrorKind::Arithmetic
        ));
        env.insert_rel("T", rel_ints(&["a"], &[vec![1]]))
            .expect("T");
        let boom = rel("T")
            .extend("x", div(lit_int(1), lit_int(0)))
            .join(dum())
            .finish()
            .expect("join");
        assert!(matches!(
            interpret(&mut env, &boom).expect_err("left").kind,
            ErrorKind::Arithmetic
        ));
        let other = dum()
            .join(rel("T").extend("x", div(lit_int(1), lit_int(0))))
            .finish()
            .expect("join");
        assert!(matches!(
            interpret(&mut env, &other).expect_err("right").kind,
            ErrorKind::Arithmetic
        ));
        env.insert_rel("E", rel_ints(&["a"], &[])).expect("E");
        let quiet = rel("E")
            .extend("x", div(lit_int(1), lit_int(0)))
            .finish()
            .expect("empty");
        let result = interpret(&mut env, &quiet).expect("no tuple, no division");
        assert!(result.is_empty());
        assert_eq!(result.heading().attrs()[1].name.as_str(), "x");
        assert_eq!(result.heading().attrs()[1].ty, builtin("Int"));
    }

    #[test]
    fn cast_concat_selector_and_parameters() {
        let mut env = Env::new();
        let dec = TypeRef::dec(18, 4).expect("dec");
        let value = closed_value(&mut env, cast(lit_int(199), dec)).expect("cast");
        assert_eq!(
            value,
            Value::Dec {
                minor: 1_990_000,
                precision: 18,
                scale: 4,
            }
        );
        let three = cast(lit_int(3), TypeRef::dec(2, 1).expect("dec"));
        let two = cast(lit_int(2), TypeRef::dec(2, 1).expect("dec"));
        let err =
            closed_value(&mut env, cast(div(three, two), builtin("Int"))).expect_err("fraction");
        assert!(matches!(err.kind, ErrorKind::Arithmetic));
        let text = closed_value(&mut env, builder::concat(lit_text("Lon"), lit_text("don")))
            .expect("concat");
        assert_eq!(text, Value::Text("London".into()));
        define(
            &mut env,
            type_def(
                "Sno",
                builtin("Text"),
                Some(BoolExpr::Cmp(
                    attr("value").expect("value"),
                    CmpOp::Ne,
                    lit_text(""),
                )),
            )
            .expect("sno"),
        );
        let sno = closed_value(
            &mut env,
            ScalarExpr::Selector {
                ty: ident("Sno"),
                arg: Box::new(lit_text("S1")),
            },
        )
        .expect("selector");
        let the = closed_value(
            &mut env,
            ScalarExpr::The(Box::new(ScalarExpr::Selector {
                ty: ident("Sno"),
                arg: Box::new(lit_text("S1")),
            })),
        )
        .expect("the");
        assert_eq!(the, Value::Text("S1".into()));
        assert!(matches!(sno, Value::Nominal { .. }));
        let err = closed_value(
            &mut env,
            ScalarExpr::Selector {
                ty: ident("Sno"),
                arg: Box::new(lit_text("")),
            },
        )
        .expect_err("constraint");
        assert!(matches!(
            err.kind,
            ErrorKind::Constraint {
                kind: ConstraintKind::Type,
                ..
            }
        ));
        env.insert_rel("S", rel_ints(&["status"], &[vec![20], vec![10]]))
            .expect("S");
        env.set_params(vec![Value::Int(20)]);
        let query = rel("S")
            .restrict(BoolExpr::Cmp(
                attr("status").expect("status"),
                CmpOp::Ge,
                param(1).expect("param"),
            ))
            .finish()
            .expect("query");
        assert_eq!(
            interpret(&mut env, &query).expect("eval"),
            rel_ints(&["status"], &[vec![20]])
        );
    }

    #[test]
    fn sums_match_construct_and_fall_through() {
        let mut env = Env::new();
        define(
            &mut env,
            union_type(
                "Shape",
                &[],
                &[
                    VariantDef {
                        name: ident("Circle"),
                        fields: vec![(ident("radius"), builtin("Int"))],
                    },
                    VariantDef {
                        name: ident("Rect"),
                        fields: vec![(ident("w"), builtin("Int")), (ident("h"), builtin("Int"))],
                    },
                    VariantDef {
                        name: ident("Point"),
                        fields: Vec::new(),
                    },
                ],
                None,
            )
            .expect("shape"),
        );
        let circle =
            construct(builtin("Shape"), "Circle", &[("radius", lit_int(3))]).expect("circle");
        let rect = construct(
            builtin("Shape"),
            "Rect",
            &[("w", lit_int(1)), ("h", lit_int(1))],
        )
        .expect("rect");
        let point = construct(builtin("Shape"), "Point", &[]).expect("point");
        let order = dee()
            .extend_all(&[("c", circle.clone()), ("r", rect), ("p", point.clone())])
            .extend(
                "n",
                ScalarExpr::If {
                    cond: Box::new(BoolExpr::And(
                        Box::new(BoolExpr::Cmp(
                            attr("c").expect("c"),
                            CmpOp::Lt,
                            attr("r").expect("r"),
                        )),
                        Box::new(BoolExpr::Cmp(
                            attr("r").expect("r"),
                            CmpOp::Lt,
                            attr("p").expect("p"),
                        )),
                    )),
                    then_: Box::new(lit_int(1)),
                    else_: Box::new(lit_int(0)),
                },
            )
            .finish()
            .expect("order");
        assert_eq!(
            cell(&interpret(&mut env, &order).expect("eval"), "n"),
            Value::Int(1)
        );
        let classified = dee()
            .extend("shape", circle)
            .extend(
                "n",
                case_expr(
                    attr("shape").expect("shape"),
                    vec![
                        CaseArm {
                            pattern: Pattern::Variant {
                                ty: ident("Shape"),
                                args: Vec::new(),
                                variant: ident("Circle"),
                                fields: vec![FieldPat {
                                    field: ident("radius"),
                                    pat: Some(Box::new(Pattern::Bind(ident("r")))),
                                }],
                            },
                            guard: None,
                            body: CaseBody::Scalar(Box::new(attr("r").expect("r"))),
                        },
                        CaseArm {
                            pattern: Pattern::Variant {
                                ty: ident("Shape"),
                                args: Vec::new(),
                                variant: ident("Point"),
                                fields: Vec::new(),
                            },
                            guard: None,
                            body: CaseBody::Scalar(Box::new(lit_int(0))),
                        },
                        CaseArm {
                            pattern: Pattern::Wild,
                            guard: None,
                            body: CaseBody::Scalar(Box::new(lit_int(-1))),
                        },
                    ],
                ),
            )
            .finish()
            .expect("case");
        assert_eq!(
            cell(&interpret(&mut env, &classified).expect("eval"), "n"),
            Value::Int(3)
        );
        let is_point = dee()
            .extend("shape", point.clone())
            .extend(
                "n",
                ScalarExpr::If {
                    cond: Box::new(
                        is_variant(attr("shape").expect("shape"), builtin("Shape"), "Point")
                            .expect("is"),
                    ),
                    then_: Box::new(lit_int(1)),
                    else_: Box::new(lit_int(0)),
                },
            )
            .finish()
            .expect("is");
        assert_eq!(
            cell(&interpret(&mut env, &is_point).expect("eval"), "n"),
            Value::Int(1)
        );
        let open = dee()
            .extend("shape", point)
            .extend(
                "n",
                case_expr(
                    attr("shape").expect("shape"),
                    vec![CaseArm {
                        pattern: Pattern::Variant {
                            ty: ident("Shape"),
                            args: Vec::new(),
                            variant: ident("Circle"),
                            fields: vec![FieldPat {
                                field: ident("radius"),
                                pat: Some(Box::new(Pattern::Wild)),
                            }],
                        },
                        guard: None,
                        body: CaseBody::Scalar(Box::new(lit_int(1))),
                    }],
                ),
            )
            .finish()
            .expect("open");
        let err = interpret(&mut env, &open).expect_err("fallthrough");
        assert!(matches!(err.kind, ErrorKind::Internal("case fell through")));
        let safe = dee()
            .extend(
                "shape",
                construct(builtin("Shape"), "Point", &[]).expect("point"),
            )
            .extend(
                "n",
                case_expr(
                    attr("shape").expect("shape"),
                    vec![
                        CaseArm {
                            pattern: Pattern::Variant {
                                ty: ident("Shape"),
                                args: Vec::new(),
                                variant: ident("Point"),
                                fields: Vec::new(),
                            },
                            guard: None,
                            body: CaseBody::Scalar(Box::new(lit_int(1))),
                        },
                        CaseArm {
                            pattern: Pattern::Variant {
                                ty: ident("Shape"),
                                args: Vec::new(),
                                variant: ident("Circle"),
                                fields: vec![FieldPat {
                                    field: ident("radius"),
                                    pat: Some(Box::new(Pattern::Bind(ident("r")))),
                                }],
                            },
                            guard: None,
                            body: CaseBody::Scalar(Box::new(div(
                                attr("r").expect("r"),
                                lit_int(0),
                            ))),
                        },
                        CaseArm {
                            pattern: Pattern::Wild,
                            guard: None,
                            body: CaseBody::Scalar(Box::new(lit_int(0))),
                        },
                    ],
                ),
            )
            .finish()
            .expect("safe");
        assert_eq!(
            cell(&interpret(&mut env, &safe).expect("eval"), "n"),
            Value::Int(1)
        );
    }

    #[test]
    fn option_instantiations_are_distinct_nominal_types() {
        let mut env = Env::new();
        let none = construct(
            type_app("Option", &[builtin("Int")]).expect("app"),
            "None",
            &[],
        )
        .expect("none");
        let some = construct(
            type_app("Option", &[builtin("Int")]).expect("app"),
            "Some",
            &[("value", lit_int(1))],
        )
        .expect("some");
        let order = dee()
            .extend_all(&[("n", none), ("s", some)])
            .extend(
                "k",
                ScalarExpr::If {
                    cond: Box::new(BoolExpr::Cmp(
                        attr("n").expect("n"),
                        CmpOp::Lt,
                        attr("s").expect("s"),
                    )),
                    then_: Box::new(lit_int(1)),
                    else_: Box::new(lit_int(0)),
                },
            )
            .finish()
            .expect("order");
        assert_eq!(
            cell(&interpret(&mut env, &order).expect("eval"), "k"),
            Value::Int(1)
        );
        let mixed = dee()
            .extend_all(&[
                (
                    "a",
                    construct(
                        type_app("Option", &[builtin("Int")]).expect("int"),
                        "None",
                        &[],
                    )
                    .expect("a"),
                ),
                (
                    "b",
                    construct(
                        type_app("Option", &[builtin("Text")]).expect("text"),
                        "None",
                        &[],
                    )
                    .expect("b"),
                ),
            ])
            .extend(
                "k",
                ScalarExpr::If {
                    cond: Box::new(BoolExpr::Cmp(
                        attr("a").expect("a"),
                        CmpOp::Eq,
                        attr("b").expect("b"),
                    )),
                    then_: Box::new(lit_int(1)),
                    else_: Box::new(lit_int(0)),
                },
            )
            .finish()
            .expect("mixed");
        assert!(matches!(
            interpret(&mut env, &mixed).expect_err("types").kind,
            ErrorKind::Type
        ));
        let bare = construct(builtin("Option"), "None", &[]).expect("bare");
        assert!(matches!(
            closed_value(&mut env, bare).expect_err("template").kind,
            ErrorKind::Type
        ));
    }

    #[test]
    fn nesting_past_four_constructors_is_rejected() {
        let mut env = Env::new();
        define(
            &mut env,
            union_type(
                "Expr",
                &[],
                &[
                    VariantDef {
                        name: ident("Lit"),
                        fields: vec![(ident("n"), builtin("Int"))],
                    },
                    VariantDef {
                        name: ident("Add"),
                        fields: vec![
                            (ident("left"), builtin("Expr")),
                            (ident("right"), builtin("Expr")),
                        ],
                    },
                ],
                None,
            )
            .expect("expr"),
        );
        let mut expr = construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit");
        for _ in 0..3 {
            expr = construct(
                builtin("Expr"),
                "Add",
                &[
                    ("left", expr),
                    (
                        "right",
                        construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit"),
                    ),
                ],
            )
            .expect("add");
        }
        closed_value(&mut env, expr).expect("depth 4");
        let mut expr = construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit");
        for _ in 0..4 {
            expr = construct(
                builtin("Expr"),
                "Add",
                &[
                    ("left", expr),
                    (
                        "right",
                        construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit"),
                    ),
                ],
            )
            .expect("add");
        }
        let err = closed_value(&mut env, expr).expect_err("depth 5");
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::Depth)));
    }

    fn count(name: &str) -> AggItem {
        AggItem {
            name: ident(name),
            func: AggFunc::Count,
            arg: None,
        }
    }

    fn agg(name: &str, func: AggFunc, arg: ScalarExpr) -> AggItem {
        AggItem {
            name: ident(name),
            func,
            arg: Some(arg),
        }
    }

    fn lit_bool(value: bool) -> ScalarExpr {
        ScalarExpr::Lit(crate::ast::Literal::Bool(value))
    }

    fn names(relation: &RelationValue) -> Vec<&str> {
        relation
            .heading()
            .attrs()
            .iter()
            .map(|attr| attr.name.as_str())
            .collect()
    }

    #[test]
    fn summarize_groups_and_the_empty_grand_aggregate() {
        let mut env = Env::new();
        let rows = rel_ints(&["a", "b"], &[vec![1, 10], vec![1, 20], vec![2, 5]]);
        env.insert_rel("S", rows).expect("S");
        let grouped = rel("S")
            .summarize(
                &["a"],
                vec![
                    count("n"),
                    agg("total", AggFunc::Sum, attr("b").expect("b")),
                ],
            )
            .finish()
            .expect("summarize");
        let result = interpret(&mut env, &grouped).expect("eval");
        assert_eq!(names(&result), ["a", "n", "total"]);
        assert_eq!(
            result,
            rel_ints(&["a", "n", "total"], &[vec![1, 2, 30], vec![2, 1, 5]])
        );
        let ordered = rel("S")
            .summarize(&["b", "a"], vec![count("n")])
            .finish()
            .expect("order");
        assert_eq!(
            names(&interpret(&mut env, &ordered).expect("order")),
            ["b", "a", "n"]
        );
        let grand = rel("S")
            .summarize(
                &[],
                vec![
                    count("n"),
                    agg("lo", AggFunc::Min, attr("b").expect("b")),
                    agg("hi", AggFunc::Max, attr("b").expect("b")),
                    agg("total", AggFunc::Sum, attr("b").expect("b")),
                ],
            )
            .finish()
            .expect("grand");
        let result = interpret(&mut env, &grand).expect("grand");
        assert_eq!(cell(&result, "n"), Value::Int(3));
        assert_eq!(cell(&result, "lo"), Value::Int(5));
        assert_eq!(cell(&result, "hi"), Value::Int(20));
        assert_eq!(cell(&result, "total"), Value::Int(35));
        env.insert_rel("E", rel_ints(&["a", "b"], &[])).expect("E");
        let empty_by = rel("E")
            .summarize(
                &["a"],
                vec![agg("x", AggFunc::Sum, div(lit_int(1), lit_int(0)))],
            )
            .finish()
            .expect("empty by");
        let result = interpret(&mut env, &empty_by).expect("no group, no division");
        assert!(result.is_empty());
        assert_eq!(names(&result), ["a", "x"]);
        let grand_count = rel("E")
            .summarize(&[], vec![count("n")])
            .finish()
            .expect("count");
        assert_eq!(
            cell(&interpret(&mut env, &grand_count).expect("zero"), "n"),
            Value::Int(0)
        );
        for func in [
            AggFunc::Sum,
            AggFunc::Min,
            AggFunc::Max,
            AggFunc::And,
            AggFunc::Or,
        ] {
            let arg = if func == AggFunc::And || func == AggFunc::Or {
                lit_bool(true)
            } else {
                attr("b").expect("b")
            };
            let query = rel("E")
                .summarize(&[], vec![agg("x", func, arg)])
                .finish()
                .expect("empty");
            assert!(matches!(
                interpret(&mut env, &query).expect_err("empty").kind,
                ErrorKind::Arithmetic
            ));
        }
        let bad = rel("S")
            .summarize(
                &[],
                vec![agg("x", AggFunc::Sum, attr("missing").expect("missing"))],
            )
            .finish()
            .expect("missing");
        assert!(matches!(
            interpret(&mut env, &bad).expect_err("name").kind,
            ErrorKind::Type
        ));
        let counted = rel("S")
            .summarize(
                &[],
                vec![AggItem {
                    name: ident("n"),
                    func: AggFunc::Count,
                    arg: Some(lit_int(1)),
                }],
            )
            .finish()
            .expect("count arg");
        assert!(matches!(
            interpret(&mut env, &counted).expect_err("count").kind,
            ErrorKind::Type
        ));
        let duplicate = rel("S")
            .summarize(&["a"], vec![count("a")])
            .finish()
            .expect("dup");
        assert!(matches!(
            interpret(&mut env, &duplicate).expect_err("dup").kind,
            ErrorKind::Type
        ));
        env.insert_rel("K", rel_ints(&["k"], &[vec![1], vec![2]]))
            .expect("K");
        let exploding = ScalarExpr::If {
            cond: Box::new(BoolExpr::Cmp(attr("k").expect("k"), CmpOp::Eq, lit_int(1))),
            then_: Box::new(lit_bool(false)),
            else_: Box::new(ScalarExpr::If {
                cond: Box::new(BoolExpr::Cmp(
                    div(lit_int(1), lit_int(0)),
                    CmpOp::Eq,
                    lit_int(1),
                )),
                then_: Box::new(lit_bool(true)),
                else_: Box::new(lit_bool(false)),
            }),
        };
        let query = rel("K")
            .summarize(&[], vec![agg("x", AggFunc::And, exploding)])
            .finish()
            .expect("and");
        assert!(matches!(
            interpret(&mut env, &query).expect_err("later tuple").kind,
            ErrorKind::Arithmetic
        ));
    }

    #[test]
    fn group_ungroup_wrap_and_unwrap() {
        let mut env = Env::new();
        let rows = rel_ints(
            &["a", "b", "c"],
            &[vec![1, 10, 7], vec![1, 20, 8], vec![2, 30, 9]],
        );
        env.insert_rel("R", rows.clone()).expect("R");
        let grouped = rel("R").group(&["c", "b"], "g").finish().expect("group");
        let result = interpret(&mut env, &grouped).expect("group");
        assert_eq!(names(&result), ["a", "g"]);
        let g1 = rel_ints(&["c", "b"], &[vec![7, 10], vec![8, 20]]);
        let g2 = rel_ints(&["c", "b"], &[vec![9, 30]]);
        let heading = Heading::try_new(vec![
            (ident("a"), builtin("Int")),
            (ident("g"), TypeRef::Relation(g1.heading().clone())),
        ])
        .expect("heading");
        let expected = RelationValue::try_new(
            heading,
            [
                Tuple::new(vec![Value::Int(1), Value::Relation(g1)]),
                Tuple::new(vec![Value::Int(2), Value::Relation(g2)]),
            ],
        )
        .expect("expected");
        assert_eq!(result, expected);
        let round = rel("R")
            .group(&["c", "b"], "g")
            .ungroup("g")
            .finish()
            .expect("ungroup");
        let result = interpret(&mut env, &round).expect("ungroup");
        assert_eq!(names(&result), ["a", "c", "b"]);
        assert_eq!(result, rows);
        let wrapped = rel("R").wrap(&["c", "b"], "t").finish().expect("wrap");
        let result = interpret(&mut env, &wrapped).expect("wrap");
        assert_eq!(names(&result), ["a", "t"]);
        let unwrapped = rel("R")
            .wrap(&["c", "b"], "t")
            .unwrap("t")
            .finish()
            .expect("unwrap");
        let result = interpret(&mut env, &unwrapped).expect("unwrap");
        assert_eq!(names(&result), ["a", "c", "b"]);
        assert_eq!(result, rows);
        env.insert_rel("E", rel_ints(&["a", "b"], &[])).expect("E");
        let all = rel("E").group(&["a", "b"], "g").finish().expect("all");
        let result = interpret(&mut env, &all).expect("all");
        assert_eq!(result.len(), 1);
        assert_eq!(names(&result), ["g"]);
        assert_eq!(
            cell(&result, "g"),
            Value::Relation(rel_ints(&["a", "b"], &[]))
        );
        let none = rel("E").group(&["a"], "g").finish().expect("none");
        let result = interpret(&mut env, &none).expect("none");
        assert!(result.is_empty());
        assert_eq!(names(&result), ["b", "g"]);
        let wrapped_empty = rel("E")
            .wrap(&["a", "b"], "t")
            .finish()
            .expect("wrap empty");
        let result = interpret(&mut env, &wrapped_empty).expect("wrap empty");
        assert!(result.is_empty());
        assert_eq!(names(&result), ["t"]);
        let full = rel("R")
            .group(&["a", "b", "c"], "g")
            .finish()
            .expect("full");
        let result = interpret(&mut env, &full).expect("full");
        assert_eq!(result.len(), 1);
        assert_eq!(cell(&result, "g"), Value::Relation(rows));
        let nested = Heading::try_new(vec![(ident("a"), builtin("Int"))]).expect("nested");
        let heading = Heading::try_new(vec![
            (ident("k"), builtin("Int")),
            (ident("parts"), TypeRef::Relation(nested.clone())),
        ])
        .expect("heading");
        let empty = RelationValue::try_new(nested.clone(), []).expect("empty");
        let some =
            RelationValue::try_new(nested, [Tuple::new(vec![Value::Int(10)])]).expect("some");
        env.insert_rel(
            "P",
            RelationValue::try_new(
                heading,
                [
                    Tuple::new(vec![Value::Int(1), Value::Relation(empty)]),
                    Tuple::new(vec![Value::Int(2), Value::Relation(some)]),
                ],
            )
            .expect("P"),
        )
        .expect("insert");
        let flat = rel("P").ungroup("parts").finish().expect("flat");
        let result = interpret(&mut env, &flat).expect("flat");
        assert_eq!(names(&result), ["k", "a"]);
        assert_eq!(result, rel_ints(&["k", "a"], &[vec![2, 10]]));
        let info = Heading::try_new(vec![(ident("city"), builtin("Text"))]).expect("info");
        let heading = Heading::try_new(vec![
            (ident("info"), TypeRef::Tuple(info)),
            (ident("city"), builtin("Text")),
        ])
        .expect("heading");
        env.insert_rel(
            "C",
            RelationValue::try_new(
                heading,
                [Tuple::new(vec![
                    Value::Tuple(Tuple::new(vec![Value::Text("London".into())])),
                    Value::Text("Paris".into()),
                ])],
            )
            .expect("C"),
        )
        .expect("insert");
        let err = interpret(&mut env, &rel("C").unwrap("info").finish().expect("unwrap"))
            .expect_err("collide");
        assert!(matches!(err.kind, ErrorKind::Type));
        let err = interpret(
            &mut env,
            &rel("R").group(&["a"], "b").finish().expect("collide"),
        )
        .expect_err("name");
        assert!(matches!(err.kind, ErrorKind::Type));
    }

    #[test]
    fn group_counts_the_relation_toward_nesting_depth() {
        let mut env = Env::new();
        define(
            &mut env,
            union_type(
                "Expr",
                &[],
                &[
                    VariantDef {
                        name: ident("Lit"),
                        fields: vec![(ident("n"), builtin("Int"))],
                    },
                    VariantDef {
                        name: ident("Add"),
                        fields: vec![
                            (ident("left"), builtin("Expr")),
                            (ident("right"), builtin("Expr")),
                        ],
                    },
                ],
                None,
            )
            .expect("expr"),
        );
        let nest = |levels: usize| {
            let mut expr = construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit");
            for _ in 0..levels {
                expr = construct(
                    builtin("Expr"),
                    "Add",
                    &[
                        ("left", expr),
                        (
                            "right",
                            construct(builtin("Expr"), "Lit", &[("n", lit_int(1))]).expect("lit"),
                        ),
                    ],
                )
                .expect("add");
            }
            expr
        };
        let legal = dee()
            .extend("v", nest(2))
            .group(&["v"], "g")
            .finish()
            .expect("group");
        interpret(&mut env, &legal).expect("relation depth 4");
        let deep = nest(3);
        let grouped = dee()
            .extend("v", deep.clone())
            .group(&["v"], "g")
            .finish()
            .expect("group");
        assert!(matches!(
            interpret(&mut env, &grouped).expect_err("depth").kind,
            ErrorKind::Limits(LimitKind::Depth)
        ));
        let wrapped = dee()
            .extend("v", deep)
            .wrap(&["v"], "t")
            .finish()
            .expect("wrap");
        assert!(matches!(
            interpret(&mut env, &wrapped).expect_err("depth").kind,
            ErrorKind::Limits(LimitKind::Depth)
        ));
    }

    #[test]
    fn relation_comparison_and_tuple_patterns() {
        let mut env = Env::new();
        env.insert_rel("S", rel_ints(&["a"], &[vec![1], vec![2]]))
            .expect("S");
        env.insert_rel("T", rel_ints(&["a"], &[vec![1]]))
            .expect("T");
        let pred = BoolExpr::RelCmp(
            Box::new(RelExpr::Var(ident("T"))),
            RelCmpOp::Subset,
            Box::new(RelExpr::Var(ident("S"))),
        );
        let query = rel("S")
            .restrict(pred)
            .project(["a"])
            .finish()
            .expect("query");
        assert_eq!(interpret(&mut env, &query).expect("eval").len(), 2);
        let inner = Heading::try_new(vec![
            (ident("city"), builtin("Text")),
            (ident("status"), builtin("Int")),
        ])
        .expect("inner");
        let heading =
            Heading::try_new(vec![(ident("info"), TypeRef::Tuple(inner))]).expect("heading");
        let tuple = Tuple::new(vec![Value::Tuple(Tuple::new(vec![
            Value::Text("London".into()),
            Value::Int(20),
        ]))]);
        env.insert_rel("R", RelationValue::try_new(heading, [tuple]).expect("R"))
            .expect("insert");
        let query = rel("R")
            .extend(
                "city",
                case_expr(
                    attr("info").expect("info"),
                    vec![CaseArm {
                        pattern: Pattern::Tuple(vec![
                            FieldPat {
                                field: ident("city"),
                                pat: Some(Box::new(Pattern::Bind(ident("c")))),
                            },
                            FieldPat {
                                field: ident("status"),
                                pat: Some(Box::new(Pattern::Wild)),
                            },
                        ]),
                        guard: None,
                        body: CaseBody::Scalar(Box::new(attr("c").expect("c"))),
                    }],
                ),
            )
            .finish()
            .expect("case");
        assert_eq!(
            cell(&interpret(&mut env, &query).expect("eval"), "city"),
            Value::Text("London".into())
        );
    }

    #[test]
    fn metamorphic_identities_hold_for_fixed_seeds() {
        for seed in [1_u64, 7] {
            let mut rng = Rng(seed);
            for _ in 0..8 {
                let mut env = Env::new();
                let left = gen_rel(&mut rng);
                let middle = gen_rel(&mut rng);
                let right = gen_rel(&mut rng);
                env.insert_rel("r", left.clone()).expect("r");
                env.insert_rel("s", middle).expect("s");
                env.insert_rel("t", right).expect("t");
                let union = interpret(&mut env, &rel("r").union(rel("r")).finish().expect("u"))
                    .expect("union");
                assert_eq!(union, left);
                let cleared = interpret(&mut env, &rel("r").minus(rel("r")).finish().expect("m"))
                    .expect("minus");
                assert!(cleared.is_empty());
                assert_eq!(cleared.heading(), left.heading());
                assert_eq!(
                    interpret(&mut env, &rel("r").join(dee()).finish().expect("dee")).expect("dee"),
                    left
                );
                assert_eq!(
                    interpret(&mut env, &rel("r").join(rel("s")).finish().expect("js"))
                        .expect("js"),
                    interpret(&mut env, &rel("s").join(rel("r")).finish().expect("sj"))
                        .expect("sj")
                );
                assert_eq!(
                    interpret(
                        &mut env,
                        &rel("r")
                            .join(rel("s"))
                            .join(rel("t"))
                            .finish()
                            .expect("left")
                    )
                    .expect("assoc"),
                    interpret(
                        &mut env,
                        &rel("r")
                            .join(rel("s").join(rel("t")))
                            .finish()
                            .expect("right")
                    )
                    .expect("assoc")
                );
                let name = left.heading().attrs()[0].name.as_str();
                let once = interpret(&mut env, &rel("r").project([name]).finish().expect("p"))
                    .expect("once");
                let twice = interpret(
                    &mut env,
                    &rel("r")
                        .project([name])
                        .project([name])
                        .finish()
                        .expect("pp"),
                )
                .expect("twice");
                assert_eq!(once, twice);
                let parts = rel("r")
                    .matching(rel("s"))
                    .union(rel("r").not_matching(rel("s")))
                    .finish()
                    .expect("parts");
                assert_eq!(interpret(&mut env, &parts).expect("parts"), left);
                if left.heading().get(&ident("a")).is_some() {
                    let both = rel("r")
                        .restrict(BoolExpr::And(
                            Box::new(attr("a").expect("a").ge(lit_int(1))),
                            Box::new(BoolExpr::Cmp(attr("a").expect("a"), CmpOp::Le, lit_int(2))),
                        ))
                        .finish()
                        .expect("both");
                    let split = rel("r")
                        .restrict(attr("a").expect("a").ge(lit_int(1)))
                        .restrict(BoolExpr::Cmp(attr("a").expect("a"), CmpOp::Le, lit_int(2)))
                        .finish()
                        .expect("split");
                    assert_eq!(
                        interpret(&mut env, &both).expect("both"),
                        interpret(&mut env, &split).expect("split")
                    );
                }
            }
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }

    fn gen_rel(rng: &mut Rng) -> RelationValue {
        let mask = rng.below(7) + 1;
        let mut names = Vec::new();
        for (index, name) in ["a", "b", "c"].into_iter().enumerate() {
            if mask & (1 << index) != 0 {
                names.push(name);
            }
        }
        let mut rows = Vec::new();
        for _ in 0..rng.below(7) {
            rows.push((0..names.len()).map(|_| rng.below(4) as i64).collect());
        }
        rel_ints(&names, &rows)
    }
}
