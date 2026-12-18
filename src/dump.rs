//! Logical dump. Load the script with `Database::execute_script` on an empty database.
//!
//! Types come first, then empty base relations, operators, indexes, constraints,
//! one assignment of every base relation, then views. Nested tuples and relations
//! are literals. A decimal of scale 0 through 18 stays exact integer arithmetic.
//! Scale 19 and above is a `digits.digits` literal.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::print::{expr_to_string, scalar_to_string, statement_to_string};
use crate::ast::{
    AggItem, BinOp, BoolExpr, CaseArm, CaseBody, Literal, OperatorBody, Pattern, RelExpr,
    RelationDef, ScalarExpr, Statement, TupleLit, TypeDef, UnaryOp, Write,
};
use crate::catalog::{catalog_rows, load_snapshot, load_type_env, scan_rel};
use crate::error::{Error, ErrorKind, Result};
use crate::logical::{CatalogSnapshot, Decl, RelKind, StoredRel, TypeEnv};
use crate::parse::parse_bool;
use crate::storage::pager::Pager;
use crate::storage::vfs::Storage;
use crate::value::{Heading, Ident, RelationValue, Tuple, TypeRef, Value};

/// Script that rebuilds the user catalog and the base relations.
pub(crate) fn script<S: Storage>(pager: &mut Pager<S>) -> Result<String> {
    let snap = load_snapshot(pager)?;
    let mut out = String::new();
    for def in type_defs(&snap.types)? {
        push(&mut out, &Statement::TypeDef(def));
    }
    let bases = bases(&snap);
    for (name, rel) in &bases {
        push(&mut out, &relation_statement(name, rel)?);
    }
    for statement in operator_statements(&snap)? {
        push(&mut out, &statement);
    }
    for statement in index_statements(pager, &snap)? {
        push(&mut out, &statement);
    }
    for statement in constraint_statements(pager)? {
        push(&mut out, &statement);
    }
    if !bases.is_empty() {
        let mut arms = Vec::with_capacity(bases.len());
        for (name, rel) in &bases {
            arms.push(assignment(pager, &snap.types, name, rel)?);
        }
        push(&mut out, &Statement::Writes(arms));
    }
    for (name, rel) in views(&snap) {
        let Some(query) = rel.view.clone() else {
            return Err(corrupt("catalog view"));
        };
        push(
            &mut out,
            &Statement::ViewDef {
                name: name.clone(),
                query,
            },
        );
    }
    Ok(out)
}

/// Canonical literal. An empty heading is `TABLE_DEE` or `TABLE_DUM`.
pub(crate) fn format_relation<S: Storage>(
    pager: &mut Pager<S>,
    relation: &RelationValue,
) -> Result<String> {
    let env = load_type_env(pager)?;
    Ok(expr_to_string(&relation_expr(&env, relation)?))
}

/// Canonical scalar for one value. Sums and possreps use `env`.
pub(crate) fn value_source(env: &TypeEnv, ty: &TypeRef, value: &Value) -> Result<String> {
    Ok(scalar_to_string(&value_expr(env, ty, value)?))
}

fn push(out: &mut String, statement: &Statement) {
    out.push_str(&statement_to_string(statement));
    out.push_str(";\n");
}

/// Callees before callers. Ready names come out in order. A cycle is corrupt:
/// a definition cannot call itself.
fn operator_statements(snap: &CatalogSnapshot) -> Result<Vec<Statement>> {
    let names: BTreeSet<Ident> = snap.operators.keys().cloned().collect();
    let mut pending: BTreeMap<Ident, BTreeSet<Ident>> = BTreeMap::new();
    for (name, op) in &snap.operators {
        pending.insert(name.clone(), operator_deps(&op.body, &names));
    }
    let mut out = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let ready: Vec<Ident> = pending
            .iter()
            .filter(|(_, deps)| deps.is_empty())
            .map(|(name, _)| name.clone())
            .collect();
        if ready.is_empty() {
            return Err(corrupt("catalog operator"));
        }
        let name = ready[0].clone();
        pending.remove(&name);
        for deps in pending.values_mut() {
            deps.remove(&name);
        }
        let Some(op) = snap.operators.get(&name) else {
            return Err(corrupt("catalog operator"));
        };
        out.push(Statement::OperatorDef {
            name,
            params: op.params.clone(),
            returns: op.returns.clone(),
            body: op.body.clone(),
        });
    }
    Ok(out)
}

fn operator_deps(body: &OperatorBody, names: &BTreeSet<Ident>) -> BTreeSet<Ident> {
    let mut deps = BTreeSet::new();
    match body {
        OperatorBody::Scalar(expr) => note_operator_scalar(expr, names, &mut deps),
        OperatorBody::Bool(expr) => note_operator_bool(expr, names, &mut deps),
        OperatorBody::Rel(expr) => note_operator_rel(expr, names, &mut deps),
    }
    deps
}

fn note_operator_name(name: &Ident, names: &BTreeSet<Ident>, deps: &mut BTreeSet<Ident>) {
    if names.contains(name) {
        deps.insert(name.clone());
    }
}

fn note_operator_bool(expr: &BoolExpr, names: &BTreeSet<Ident>, deps: &mut BTreeSet<Ident>) {
    match expr {
        BoolExpr::Lit(_) => {}
        BoolExpr::Value(scalar) => note_operator_scalar(scalar, names, deps),
        BoolExpr::Not(inner) => note_operator_bool(inner, names, deps),
        BoolExpr::And(left, right) | BoolExpr::Or(left, right) => {
            note_operator_bool(left, names, deps);
            note_operator_bool(right, names, deps);
        }
        BoolExpr::Cmp(left, _, right) | BoolExpr::StartsWith(left, right) => {
            note_operator_scalar(left, names, deps);
            note_operator_scalar(right, names, deps);
        }
        BoolExpr::RelCmp(left, _, right) => {
            note_operator_rel(left, names, deps);
            note_operator_rel(right, names, deps);
        }
        BoolExpr::Exists(inner) => note_operator_rel(inner, names, deps),
        BoolExpr::Is { scrutinee, .. } => note_operator_scalar(scrutinee, names, deps),
        BoolExpr::Case { scrutinee, arms } => {
            note_operator_scalar(scrutinee, names, deps);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    note_operator_bool(guard, names, deps);
                }
                match &arm.body {
                    CaseBody::Scalar(expr) => note_operator_scalar(expr, names, deps),
                    CaseBody::Bool(expr) => note_operator_bool(expr, names, deps),
                }
            }
        }
    }
}

fn note_operator_scalar(expr: &ScalarExpr, names: &BTreeSet<Ident>, deps: &mut BTreeSet<Ident>) {
    match expr {
        ScalarExpr::Attr { .. }
        | ScalarExpr::Lit(_)
        | ScalarExpr::ParamPos(_)
        | ScalarExpr::ParamNamed(_) => {}
        ScalarExpr::Selector { ty, arg } => {
            note_operator_name(ty, names, deps);
            note_operator_scalar(arg, names, deps);
        }
        ScalarExpr::Apply { name, args } => {
            note_operator_name(name, names, deps);
            for arg in args {
                note_operator_scalar(arg, names, deps);
            }
        }
        ScalarExpr::The(inner) | ScalarExpr::Unary { expr: inner, .. } => {
            note_operator_scalar(inner, names, deps);
        }
        ScalarExpr::Cast { expr, .. } => note_operator_scalar(expr, names, deps),
        ScalarExpr::Binary { left, right, .. } => {
            note_operator_scalar(left, names, deps);
            note_operator_scalar(right, names, deps);
        }
        ScalarExpr::If { cond, then_, else_ } => {
            note_operator_bool(cond, names, deps);
            note_operator_scalar(then_, names, deps);
            note_operator_scalar(else_, names, deps);
        }
        ScalarExpr::Construct { fields, .. } => {
            for (_, field) in fields {
                note_operator_scalar(field, names, deps);
            }
        }
        ScalarExpr::Case { scrutinee, arms } => {
            note_operator_scalar(scrutinee, names, deps);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    note_operator_bool(guard, names, deps);
                }
                match &arm.body {
                    CaseBody::Scalar(body) => note_operator_scalar(body, names, deps),
                    CaseBody::Bool(body) => note_operator_bool(body, names, deps),
                }
            }
        }
        ScalarExpr::Tuple(fields) => {
            for (_, field) in fields {
                note_operator_scalar(field, names, deps);
            }
        }
        ScalarExpr::Rel(expr) => note_operator_rel(expr, names, deps),
    }
}

fn note_operator_rel(expr: &RelExpr, names: &BTreeSet<Ident>, deps: &mut BTreeSet<Ident>) {
    match expr {
        RelExpr::Var(_) | RelExpr::Dee | RelExpr::Dum | RelExpr::Current => {}
        RelExpr::Apply { name, args } => {
            note_operator_name(name, names, deps);
            for arg in args {
                note_operator_scalar(arg, names, deps);
            }
        }
        RelExpr::Literal { tuples, .. } => {
            for tuple in tuples {
                for (_, field) in &tuple.fields {
                    note_operator_scalar(field, names, deps);
                }
            }
        }
        RelExpr::Let { value, body, .. } => {
            note_operator_rel(value, names, deps);
            note_operator_rel(body, names, deps);
        }
        RelExpr::Project { input, .. }
        | RelExpr::Rename { input, .. }
        | RelExpr::Group { input, .. }
        | RelExpr::Ungroup { input, .. }
        | RelExpr::Wrap { input, .. }
        | RelExpr::Unwrap { input, .. }
        | RelExpr::TClose { input, .. } => note_operator_rel(input, names, deps),
        RelExpr::Top {
            input, from, to, ..
        } => {
            note_operator_rel(input, names, deps);
            note_operator_scalar(from, names, deps);
            note_operator_scalar(to, names, deps);
        }
        RelExpr::Restrict { input, pred } => {
            note_operator_rel(input, names, deps);
            note_operator_bool(pred, names, deps);
        }
        RelExpr::Join(left, right)
        | RelExpr::Times(left, right)
        | RelExpr::Union(left, right)
        | RelExpr::Minus(left, right)
        | RelExpr::Intersect(left, right)
        | RelExpr::Matching(left, right)
        | RelExpr::NotMatching(left, right) => {
            note_operator_rel(left, names, deps);
            note_operator_rel(right, names, deps);
        }
        RelExpr::Extend { input, items } => {
            note_operator_rel(input, names, deps);
            for (_, item) in items {
                note_operator_scalar(item, names, deps);
            }
        }
        RelExpr::Summarize { input, aggs, .. } => {
            note_operator_rel(input, names, deps);
            for agg in aggs {
                if let Some(arg) = &agg.arg {
                    note_operator_scalar(arg, names, deps);
                }
            }
        }
    }
}

struct TypeNode {
    id: u32,
    def: TypeDef,
    deps: BTreeSet<Ident>,
}

fn type_defs(env: &TypeEnv) -> Result<Vec<TypeDef>> {
    let mut known = BTreeSet::new();
    for name in env.decls.keys() {
        if !skip_type(name) {
            known.insert(name.clone());
        }
    }
    let mut nodes = Vec::new();
    for (name, decl) in &env.decls {
        if skip_type(name) {
            continue;
        }
        let (id, def) = match decl {
            Decl::Possrep(decl) => (
                decl.type_id,
                TypeDef::Possrep {
                    name: name.clone(),
                    rep: decl.rep.clone(),
                    constraint: decl.constraint.clone(),
                },
            ),
            Decl::Sum(decl) => (
                decl.type_id,
                TypeDef::Union {
                    name: name.clone(),
                    params: decl.params.clone(),
                    variants: decl.variants.clone(),
                    constraint: decl.constraint.clone(),
                },
            ),
        };
        nodes.push(TypeNode {
            id,
            deps: dependencies(&def, &known),
            def,
        });
    }
    let mut emitted = BTreeSet::new();
    let mut out = Vec::with_capacity(nodes.len());
    while !nodes.is_empty() {
        let mut ready: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.deps.iter().all(|dep| emitted.contains(dep)))
            .map(|(index, _)| index)
            .collect();
        if ready.is_empty() {
            return Err(corrupt("catalog type cycle"));
        }
        ready.sort_by_key(|&index| nodes[index].id);
        let node = nodes.remove(ready[0]);
        emitted.insert(type_def_name(&node.def).clone());
        out.push(node.def);
    }
    Ok(out)
}

fn skip_type(name: &Ident) -> bool {
    matches!(name.as_str(), "Bool" | "Int" | "Text" | "Bytes" | "Option")
}

fn type_def_name(def: &TypeDef) -> &Ident {
    match def {
        TypeDef::Possrep { name, .. } | TypeDef::Union { name, .. } => name,
    }
}

fn dependencies(def: &TypeDef, known: &BTreeSet<Ident>) -> BTreeSet<Ident> {
    let mut deps = BTreeSet::new();
    match def {
        TypeDef::Possrep {
            name,
            rep,
            constraint,
        } => {
            walk_type(rep, name, &[], known, &mut deps);
            if let Some(pred) = constraint {
                walk_bool(pred, name, &[], known, &mut deps);
            }
        }
        TypeDef::Union {
            name,
            params,
            variants,
            constraint,
        } => {
            for variant in variants {
                for (_, ty) in &variant.fields {
                    walk_type(ty, name, params, known, &mut deps);
                }
            }
            if let Some(pred) = constraint {
                walk_bool(pred, name, params, known, &mut deps);
            }
        }
    }
    deps
}

fn note(
    name: &Ident,
    self_name: &Ident,
    params: &[Ident],
    known: &BTreeSet<Ident>,
    deps: &mut BTreeSet<Ident>,
) {
    if name != self_name && !params.iter().any(|param| param == name) && known.contains(name) {
        deps.insert(name.clone());
    }
}

fn walk_type(
    ty: &TypeRef,
    self_name: &Ident,
    params: &[Ident],
    known: &BTreeSet<Ident>,
    deps: &mut BTreeSet<Ident>,
) {
    match ty {
        TypeRef::Dec { .. } => {}
        TypeRef::Tuple(heading) | TypeRef::Relation(heading) => {
            for attr in heading.attrs() {
                walk_type(&attr.ty, self_name, params, known, deps);
            }
        }
        TypeRef::Named { name, args } => {
            note(name, self_name, params, known, deps);
            for arg in args {
                walk_type(arg, self_name, params, known, deps);
            }
        }
    }
}

fn walk_bool(
    expr: &BoolExpr,
    self_name: &Ident,
    params: &[Ident],
    known: &BTreeSet<Ident>,
    deps: &mut BTreeSet<Ident>,
) {
    match expr {
        BoolExpr::Lit(_) => {}
        BoolExpr::Value(scalar) => walk_scalar(scalar, self_name, params, known, deps),
        BoolExpr::Not(inner) => walk_bool(inner, self_name, params, known, deps),
        BoolExpr::And(left, right) | BoolExpr::Or(left, right) => {
            walk_bool(left, self_name, params, known, deps);
            walk_bool(right, self_name, params, known, deps);
        }
        BoolExpr::Cmp(left, _, right) | BoolExpr::StartsWith(left, right) => {
            walk_scalar(left, self_name, params, known, deps);
            walk_scalar(right, self_name, params, known, deps);
        }
        BoolExpr::RelCmp(left, _, right) => {
            walk_rel(left, self_name, params, known, deps);
            walk_rel(right, self_name, params, known, deps);
        }
        BoolExpr::Exists(inner) => walk_rel(inner, self_name, params, known, deps),
        BoolExpr::Is {
            scrutinee,
            ty,
            args,
            ..
        } => {
            walk_scalar(scrutinee, self_name, params, known, deps);
            note(ty, self_name, params, known, deps);
            for arg in args {
                walk_type(arg, self_name, params, known, deps);
            }
        }
        BoolExpr::Case { scrutinee, arms } => {
            walk_scalar(scrutinee, self_name, params, known, deps);
            for arm in arms {
                walk_arm(arm, self_name, params, known, deps);
            }
        }
    }
}

fn walk_arm(
    arm: &CaseArm,
    self_name: &Ident,
    params: &[Ident],
    known: &BTreeSet<Ident>,
    deps: &mut BTreeSet<Ident>,
) {
    walk_pattern(&arm.pattern, self_name, params, known, deps);
    if let Some(guard) = &arm.guard {
        walk_bool(guard, self_name, params, known, deps);
    }
    match &arm.body {
        CaseBody::Scalar(expr) => walk_scalar(expr, self_name, params, known, deps),
        CaseBody::Bool(expr) => walk_bool(expr, self_name, params, known, deps),
    }
}

fn walk_pattern(
    pat: &Pattern,
    self_name: &Ident,
    params: &[Ident],
    known: &BTreeSet<Ident>,
    deps: &mut BTreeSet<Ident>,
) {
    match pat {
        Pattern::Wild | Pattern::Bind(_) => {}
        Pattern::Variant {
            ty, args, fields, ..
        } => {
            note(ty, self_name, params, known, deps);
            for arg in args {
                walk_type(arg, self_name, params, known, deps);
            }
            for field in fields {
                if let Some(inner) = &field.pat {
                    walk_pattern(inner, self_name, params, known, deps);
                }
            }
        }
        Pattern::Tuple(fields) => {
            for field in fields {
                if let Some(inner) = &field.pat {
                    walk_pattern(inner, self_name, params, known, deps);
                }
            }
        }
    }
}

fn walk_scalar(
    expr: &ScalarExpr,
    self_name: &Ident,
    params: &[Ident],
    known: &BTreeSet<Ident>,
    deps: &mut BTreeSet<Ident>,
) {
    match expr {
        ScalarExpr::Attr { .. }
        | ScalarExpr::Lit(_)
        | ScalarExpr::ParamPos(_)
        | ScalarExpr::ParamNamed(_) => {}
        ScalarExpr::Selector { ty, arg } => {
            note(ty, self_name, params, known, deps);
            walk_scalar(arg, self_name, params, known, deps);
        }
        ScalarExpr::Apply { name, args } => {
            note(name, self_name, params, known, deps);
            for arg in args {
                walk_scalar(arg, self_name, params, known, deps);
            }
        }
        ScalarExpr::The(inner) => walk_scalar(inner, self_name, params, known, deps),
        ScalarExpr::Cast { expr, ty } => {
            walk_scalar(expr, self_name, params, known, deps);
            walk_type(ty, self_name, params, known, deps);
        }
        ScalarExpr::Unary { expr, .. } => walk_scalar(expr, self_name, params, known, deps),
        ScalarExpr::Binary { left, right, .. } => {
            walk_scalar(left, self_name, params, known, deps);
            walk_scalar(right, self_name, params, known, deps);
        }
        ScalarExpr::If { cond, then_, else_ } => {
            walk_bool(cond, self_name, params, known, deps);
            walk_scalar(then_, self_name, params, known, deps);
            walk_scalar(else_, self_name, params, known, deps);
        }
        ScalarExpr::Construct {
            ty, args, fields, ..
        } => {
            note(ty, self_name, params, known, deps);
            for arg in args {
                walk_type(arg, self_name, params, known, deps);
            }
            for (_, expr) in fields {
                walk_scalar(expr, self_name, params, known, deps);
            }
        }
        ScalarExpr::Case { scrutinee, arms } => {
            walk_scalar(scrutinee, self_name, params, known, deps);
            for arm in arms {
                walk_arm(arm, self_name, params, known, deps);
            }
        }
        ScalarExpr::Tuple(fields) => {
            for (_, expr) in fields {
                walk_scalar(expr, self_name, params, known, deps);
            }
        }
        ScalarExpr::Rel(expr) => walk_rel(expr, self_name, params, known, deps),
    }
}

fn walk_rel(
    expr: &RelExpr,
    self_name: &Ident,
    params: &[Ident],
    known: &BTreeSet<Ident>,
    deps: &mut BTreeSet<Ident>,
) {
    match expr {
        RelExpr::Var(_) | RelExpr::Dee | RelExpr::Dum | RelExpr::Current => {}
        RelExpr::Apply { name, args } => {
            note(name, self_name, params, known, deps);
            for arg in args {
                walk_scalar(arg, self_name, params, known, deps);
            }
        }
        RelExpr::Literal { heading, tuples } => {
            if let Some(heading) = heading {
                for attr in heading.attrs() {
                    walk_type(&attr.ty, self_name, params, known, deps);
                }
            }
            for tuple in tuples {
                for (_, expr) in &tuple.fields {
                    walk_scalar(expr, self_name, params, known, deps);
                }
            }
        }
        RelExpr::Let { value, body, .. } => {
            walk_rel(value, self_name, params, known, deps);
            walk_rel(body, self_name, params, known, deps);
        }
        RelExpr::Project { input, .. }
        | RelExpr::Rename { input, .. }
        | RelExpr::Group { input, .. }
        | RelExpr::Ungroup { input, .. }
        | RelExpr::Wrap { input, .. }
        | RelExpr::Unwrap { input, .. }
        | RelExpr::TClose { input, .. } => walk_rel(input, self_name, params, known, deps),
        RelExpr::Top {
            input, from, to, ..
        } => {
            walk_rel(input, self_name, params, known, deps);
            walk_scalar(from, self_name, params, known, deps);
            walk_scalar(to, self_name, params, known, deps);
        }
        RelExpr::Restrict { input, pred } => {
            walk_rel(input, self_name, params, known, deps);
            walk_bool(pred, self_name, params, known, deps);
        }
        RelExpr::Join(left, right)
        | RelExpr::Times(left, right)
        | RelExpr::Union(left, right)
        | RelExpr::Minus(left, right)
        | RelExpr::Intersect(left, right)
        | RelExpr::Matching(left, right)
        | RelExpr::NotMatching(left, right) => {
            walk_rel(left, self_name, params, known, deps);
            walk_rel(right, self_name, params, known, deps);
        }
        RelExpr::Extend { input, items } => {
            walk_rel(input, self_name, params, known, deps);
            for (_, expr) in items {
                walk_scalar(expr, self_name, params, known, deps);
            }
        }
        RelExpr::Summarize { input, aggs, .. } => {
            walk_rel(input, self_name, params, known, deps);
            for agg in aggs {
                walk_agg(agg, self_name, params, known, deps);
            }
        }
    }
}

fn walk_agg(
    item: &AggItem,
    self_name: &Ident,
    params: &[Ident],
    known: &BTreeSet<Ident>,
    deps: &mut BTreeSet<Ident>,
) {
    if let Some(arg) = &item.arg {
        walk_scalar(arg, self_name, params, known, deps);
    }
}

fn bases(snap: &CatalogSnapshot) -> Vec<(&Ident, &StoredRel)> {
    let mut rels: Vec<_> = snap
        .rels
        .iter()
        .filter(|(_, rel)| rel.kind == RelKind::Base)
        .collect();
    rels.sort_by_key(|(_, rel)| rel.id.0);
    rels
}

fn views(snap: &CatalogSnapshot) -> Vec<(&Ident, &StoredRel)> {
    let mut rels: Vec<_> = snap
        .rels
        .iter()
        .filter(|(_, rel)| rel.kind == RelKind::View)
        .collect();
    rels.sort_by_key(|(_, rel)| rel.id.0);
    rels
}

fn relation_statement(name: &Ident, rel: &StoredRel) -> Result<Statement> {
    let mut attrs = Vec::with_capacity(rel.heading.len());
    for attr in rel.heading.attrs() {
        attrs.push((attr.name.clone(), attr.ty.clone()));
    }
    let mut keys = Vec::with_capacity(rel.keys.len());
    for ordinals in &rel.keys {
        let mut names = Vec::with_capacity(ordinals.len());
        for ordinal in ordinals {
            let Some(attr) = rel.heading.attrs().get(usize::from(*ordinal)) else {
                return Err(corrupt("catalog key"));
            };
            names.push(attr.name.clone());
        }
        keys.push(names);
    }
    Ok(Statement::RelationDef(RelationDef {
        name: name.clone(),
        attrs,
        keys,
    }))
}

fn index_statements<S: Storage>(
    pager: &mut Pager<S>,
    snap: &CatalogSnapshot,
) -> Result<Vec<Statement>> {
    let attrs = catalog_rows(pager, "sys.IndexAttrs")?;
    let mut indexed = Vec::new();
    for row in catalog_rows(pager, "sys.Indexes")? {
        indexed.push((cell_int(&row, 1)?, row));
    }
    indexed.sort_by_key(|(id, _)| *id);
    let mut out = Vec::new();
    for (_, row) in indexed {
        if cell_bool(&row, 5)? {
            continue;
        }
        let name = cell_text(&row, 0)?;
        let rel = cell_text(&row, 2)?;
        if !is_base(snap, &rel) || synthesized_key(&rel, &name) {
            continue;
        }
        let root = u32::try_from(cell_int(&row, 3)?).map_err(|_| corrupt("catalog root"))?;
        let clause = if crate::storage::hash::is_distinct(pager, root)? {
            crate::ast::IndexClause::Named {
                property: Some(crate::ast::IndexProperty::Distinct),
                method: "HASH".to_owned(),
            }
        } else if cell_bool(&row, 6)? {
            crate::ast::IndexClause::Named {
                property: Some(crate::ast::IndexProperty::Sort),
                method: "BTREE".to_owned(),
            }
        } else {
            crate::ast::IndexClause::Default
        };
        out.push(Statement::IndexDef {
            name: ident(&name)?,
            rel: ident(&rel)?,
            attrs: index_attrs(&attrs, &name)?,
            clause,
        });
    }
    Ok(out)
}

fn is_base(snap: &CatalogSnapshot, name: &str) -> bool {
    snap.rels
        .iter()
        .any(|(ident, rel)| ident.as_str() == name && rel.kind == RelKind::Base)
}

fn synthesized_key(rel: &str, name: &str) -> bool {
    let Some(rest) = name.strip_prefix(rel) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("_key_") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())
}

fn index_attrs(rows: &[Tuple], name: &str) -> Result<Vec<Ident>> {
    let mut parts = Vec::new();
    for row in rows {
        if cell_text(row, 0)? != name {
            continue;
        }
        parts.push((cell_int(row, 1)?, cell_text(row, 2)?));
    }
    parts.sort_by_key(|(position, _)| *position);
    let mut names = Vec::with_capacity(parts.len());
    for (_, name) in parts {
        names.push(ident(&name)?);
    }
    if names.is_empty() {
        return Err(corrupt("catalog index"));
    }
    Ok(names)
}

fn constraint_statements<S: Storage>(pager: &mut Pager<S>) -> Result<Vec<Statement>> {
    let mut indexed = Vec::new();
    for row in catalog_rows(pager, "sys.Constraints")? {
        indexed.push((cell_int(&row, 1)?, row));
    }
    indexed.sort_by_key(|(id, _)| *id);
    let mut out = Vec::with_capacity(indexed.len());
    for (_, row) in indexed {
        let name = cell_text(&row, 0)?;
        let src = cell_text(&row, 3)?;
        let pred = parse_bool(&src).map_err(|_| corrupt("catalog constraint"))?;
        out.push(Statement::ConstraintDef {
            name: ident(&name)?,
            pred,
        });
    }
    Ok(out)
}

fn assignment<S: Storage>(
    pager: &mut Pager<S>,
    env: &TypeEnv,
    name: &Ident,
    rel: &StoredRel,
) -> Result<Write> {
    let rows = scan_rel(pager, name.as_str())?;
    Ok(Write::Assign {
        target: name.clone(),
        expr: stored_literal(env, &rel.heading, rows)?,
    })
}

fn stored_literal(env: &TypeEnv, heading: &Heading, rows: Vec<Tuple>) -> Result<RelExpr> {
    let relation =
        RelationValue::try_new(heading.clone(), rows).map_err(|_| corrupt("relation tuple"))?;
    relation_expr(env, &relation)
}

fn relation_expr(env: &TypeEnv, relation: &RelationValue) -> Result<RelExpr> {
    if relation.heading().is_empty() {
        return if relation.is_empty() {
            Ok(RelExpr::Dum)
        } else {
            Ok(RelExpr::Dee)
        };
    }
    let mut tuples = Vec::with_capacity(relation.len());
    for tuple in relation.iter() {
        tuples.push(tuple_lit(env, relation.heading(), tuple)?);
    }
    Ok(RelExpr::Literal {
        heading: Some(relation.heading().clone()),
        tuples,
    })
}

fn tuple_lit(env: &TypeEnv, heading: &Heading, tuple: &Tuple) -> Result<TupleLit> {
    if tuple.len() != heading.len() {
        return Err(corrupt("relation tuple"));
    }
    let mut fields = Vec::with_capacity(heading.len());
    for (attr, value) in heading.attrs().iter().zip(tuple.values()) {
        fields.push((attr.name.clone(), value_expr(env, &attr.ty, value)?));
    }
    Ok(TupleLit { fields })
}

fn value_expr(env: &TypeEnv, ty: &TypeRef, value: &Value) -> Result<ScalarExpr> {
    match (ty, value) {
        (TypeRef::Tuple(heading), Value::Tuple(tuple)) => {
            Ok(ScalarExpr::Tuple(tuple_lit(env, heading, tuple)?.fields))
        }
        (TypeRef::Relation(heading), Value::Relation(relation)) => {
            let aligned = align_relation(heading, relation)?;
            Ok(ScalarExpr::Rel(Box::new(relation_expr(env, &aligned)?)))
        }
        (TypeRef::Named { name, args }, Value::Bool(value))
            if args.is_empty() && name.as_str() == "Bool" =>
        {
            Ok(ScalarExpr::Lit(Literal::Bool(*value)))
        }
        (TypeRef::Named { name, args }, Value::Int(value))
            if args.is_empty() && name.as_str() == "Int" =>
        {
            Ok(int_expr(*value))
        }
        (TypeRef::Named { name, args }, Value::Text(value))
            if args.is_empty() && name.as_str() == "Text" =>
        {
            Ok(ScalarExpr::Lit(Literal::Text(value.clone())))
        }
        (TypeRef::Named { name, args }, Value::Bytes(value))
            if args.is_empty() && name.as_str() == "Bytes" =>
        {
            Ok(ScalarExpr::Lit(Literal::Bytes(value.clone())))
        }
        (
            TypeRef::Dec { precision, scale },
            Value::Dec {
                minor,
                precision: got_precision,
                scale: got_scale,
            },
        ) if precision == got_precision && scale == got_scale => {
            dec_expr(*minor, *precision, *scale)
        }
        (TypeRef::Named { name, args }, Value::Nominal { type_id, rep }) if args.is_empty() => {
            let (found, decl) = env
                .possrep_by_id(*type_id)
                .map_err(|_| corrupt("catalog type"))?;
            if &found != name {
                return Err(corrupt("catalog type"));
            }
            Ok(ScalarExpr::Selector {
                ty: name.clone(),
                arg: Box::new(value_expr(env, &decl.rep, rep)?),
            })
        }
        (
            TypeRef::Named { name, args },
            Value::Sum {
                type_id,
                variant_ord,
                fields,
            },
        ) => {
            let key = if args.is_empty() {
                TypeRef::named(name.clone())
            } else {
                TypeRef::app(name.clone(), args.clone())
            };
            let Some(inst) = env.instantiation(&key) else {
                return Err(corrupt("catalog type"));
            };
            if inst.type_id != *type_id {
                return Err(corrupt("catalog type"));
            }
            let Some(variant) = u32_index(*variant_ord).and_then(|index| inst.variants.get(index))
            else {
                return Err(corrupt("catalog type"));
            };
            if fields.len() != variant.fields.len() {
                return Err(corrupt("catalog type"));
            }
            let mut inits = Vec::with_capacity(fields.len());
            for ((field, field_ty), field_value) in variant.fields.iter().zip(fields.iter()) {
                inits.push((field.clone(), value_expr(env, field_ty, field_value)?));
            }
            Ok(ScalarExpr::Construct {
                ty: name.clone(),
                args: args.clone(),
                variant: variant.name.clone(),
                fields: inits,
            })
        }
        _ => Err(corrupt("catalog value")),
    }
}

fn int_expr(value: i64) -> ScalarExpr {
    if value == i64::MIN {
        binary(
            BinOp::Sub,
            neg(ScalarExpr::Lit(Literal::Int(i64::MAX))),
            ScalarExpr::Lit(Literal::Int(1)),
        )
    } else {
        ScalarExpr::Lit(Literal::Int(value))
    }
}

fn dec_expr(minor: i128, precision: u8, scale: u8) -> Result<ScalarExpr> {
    if scale > 18 {
        return high_scale_dec(minor, precision, scale);
    }
    let negative = minor < 0;
    let magnitude = if negative {
        minor.checked_neg().ok_or_else(|| internal("dec"))?
    } else {
        minor
    };
    let body = if magnitude == 0 {
        cast_lit(0, TypeRef::dec(precision, scale)?)
    } else {
        let wide = TypeRef::dec(38, scale)?;
        let placed = if scale == 0 {
            integer_dec(magnitude, &wide)?
        } else {
            fraction_dec(magnitude, scale, &wide)?
        };
        ScalarExpr::Cast {
            expr: Box::new(placed),
            ty: TypeRef::dec(precision, scale)?,
        }
    };
    if negative { Ok(neg(body)) } else { Ok(body) }
}

/// `digits.digits`, or `CAST` of that literal when the declared precision is wider.
fn high_scale_dec(minor: i128, precision: u8, scale: u8) -> Result<ScalarExpr> {
    let natural = scale.max(digit_count(minor));
    let lit = ScalarExpr::Lit(Literal::Dec {
        minor,
        precision: natural,
        scale,
    });
    if natural == precision {
        Ok(lit)
    } else {
        Ok(ScalarExpr::Cast {
            expr: Box::new(lit),
            ty: TypeRef::dec(precision, scale)?,
        })
    }
}

fn digit_count(minor: i128) -> u8 {
    let mut n = minor.unsigned_abs();
    if n == 0 {
        return 1;
    }
    let mut count = 0u8;
    while n > 0 {
        count += 1;
        n /= 10;
    }
    count
}

fn align_relation(heading: &Heading, relation: &RelationValue) -> Result<RelationValue> {
    if relation.heading() != heading {
        return Err(corrupt("relation tuple"));
    }
    let same_order = relation
        .heading()
        .attrs()
        .iter()
        .zip(heading.attrs())
        .all(|(found, declared)| found.name == declared.name);
    if same_order {
        return Ok(relation.clone());
    }
    let mut rows = Vec::with_capacity(relation.len());
    for tuple in relation.iter() {
        let mut values = Vec::with_capacity(heading.len());
        for attr in heading.attrs() {
            let Some(src) = relation.heading().get(&attr.name) else {
                return Err(corrupt("relation tuple"));
            };
            let Some(value) = tuple.values().get(usize::from(src.ordinal)) else {
                return Err(corrupt("relation tuple"));
            };
            values.push(value.clone());
        }
        rows.push(Tuple::new(values));
    }
    RelationValue::try_new(heading.clone(), rows).map_err(|_| corrupt("relation tuple"))
}

fn integer_dec(minor: i128, wide: &TypeRef) -> Result<ScalarExpr> {
    let mut chunks = Vec::new();
    let mut rest = minor;
    while rest > 0 {
        let chunk = rest % 1_000_000_000;
        let Ok(chunk) = i64::try_from(chunk) else {
            return Err(internal("dec"));
        };
        chunks.push(chunk);
        rest /= 1_000_000_000;
    }
    chunks.reverse();
    let Some(first) = chunks.first().copied() else {
        return Err(internal("dec"));
    };
    let billion = cast_lit(1_000_000_000, wide.clone());
    let mut acc = cast_lit(first, wide.clone());
    for chunk in chunks.into_iter().skip(1) {
        acc = binary(
            BinOp::Add,
            binary(BinOp::Mul, acc, billion.clone()),
            cast_lit(chunk, wide.clone()),
        );
    }
    Ok(acc)
}

fn fraction_dec(minor: i128, scale: u8, wide: &TypeRef) -> Result<ScalarExpr> {
    let doubled = u32::from(scale).saturating_mul(2);
    let two_pow = pow10(doubled)?;
    let mut base: i128 = 1_000_000_000;
    while base > 10 && (base - 1).checked_mul(two_pow).is_none() {
        base /= 10;
    }
    if base <= 1 || (base - 1).checked_mul(two_pow).is_none() {
        return Err(no_decimal());
    }
    let step = base.ilog10();
    let mut parts = Vec::new();
    let mut rest = minor;
    let mut shift = 0u32;
    while rest > 0 {
        let chunk = rest % base;
        if chunk != 0 {
            parts.push((chunk, shift));
        }
        rest /= base;
        shift = shift.checked_add(step).ok_or_else(|| internal("dec"))?;
    }
    let Some((first_chunk, first_shift)) = parts.first().copied() else {
        return Err(internal("dec"));
    };
    let mut acc = place_chunk(first_chunk, first_shift, scale, two_pow, wide)?;
    for (chunk, shift) in parts.into_iter().skip(1) {
        acc = binary(
            BinOp::Add,
            acc,
            place_chunk(chunk, shift, scale, two_pow, wide)?,
        );
    }
    Ok(acc)
}

fn place_chunk(
    chunk: i128,
    shift: u32,
    scale: u8,
    two_pow: i128,
    wide: &TypeRef,
) -> Result<ScalarExpr> {
    let scale_pow = pow10_i64(u32::from(scale))?;
    let shifted = chunk.checked_mul(pow10(shift)?).ok_or_else(no_decimal)?;
    if let Ok(literal) = i64::try_from(shifted)
        && shifted.checked_mul(two_pow).is_some()
    {
        return Ok(binary(
            BinOp::Div,
            cast_lit(literal, wide.clone()),
            cast_lit(scale_pow, wide.clone()),
        ));
    }
    if chunk.checked_mul(two_pow).is_none() {
        return Err(no_decimal());
    }
    let Ok(chunk_lit) = i64::try_from(chunk) else {
        return Err(no_decimal());
    };
    let mut expr = binary(
        BinOp::Div,
        cast_lit(chunk_lit, wide.clone()),
        cast_lit(scale_pow, wide.clone()),
    );
    let ten = cast_lit(10, wide.clone());
    let factor = pow10(u32::from(scale) + 1)?;
    let mut minor = chunk;
    for _ in 0..shift {
        if minor.checked_mul(factor).is_none() {
            return Err(no_decimal());
        }
        minor = minor.checked_mul(10).ok_or_else(no_decimal)?;
        expr = binary(BinOp::Mul, expr, ten.clone());
    }
    Ok(expr)
}

fn cast_lit(value: i64, ty: TypeRef) -> ScalarExpr {
    ScalarExpr::Cast {
        expr: Box::new(ScalarExpr::Lit(Literal::Int(value))),
        ty,
    }
}

fn binary(op: BinOp, left: ScalarExpr, right: ScalarExpr) -> ScalarExpr {
    ScalarExpr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn neg(expr: ScalarExpr) -> ScalarExpr {
    ScalarExpr::Unary {
        op: UnaryOp::Neg,
        expr: Box::new(expr),
    }
}

fn pow10(exp: u32) -> Result<i128> {
    10i128.checked_pow(exp).ok_or_else(|| internal("dec"))
}

fn pow10_i64(exp: u32) -> Result<i64> {
    i64::try_from(pow10(exp)?).map_err(|_| internal("dec"))
}

fn u32_index(value: u32) -> Option<usize> {
    usize::try_from(value).ok()
}

fn ident(name: &str) -> Result<Ident> {
    Ident::new(name).map_err(|_| corrupt("catalog name"))
}

fn cell_text(tuple: &Tuple, index: usize) -> Result<String> {
    match tuple.values().get(index) {
        Some(Value::Text(value)) => Ok(value.clone()),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn cell_int(tuple: &Tuple, index: usize) -> Result<i64> {
    match tuple.values().get(index) {
        Some(Value::Int(value)) => Ok(*value),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn cell_bool(tuple: &Tuple, index: usize) -> Result<bool> {
    match tuple.values().get(index) {
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn corrupt(message: &str) -> Error {
    Error::new(ErrorKind::Corruption { page_id: None }, message)
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

fn no_decimal() -> Error {
    Error::new(
        ErrorKind::Unsupported("dump"),
        "decimal value has no literal",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::{Database, OpenOptions, Outcome};
    use crate::value::Ident;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rels-dump-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn creating() -> OpenOptions {
        OpenOptions {
            create: true,
            ..OpenOptions::default()
        }
    }

    fn open(path: &Path) -> Database {
        Database::open(path, creating()).expect("create")
    }

    fn scan(db: &mut Database, name: &str) -> Vec<Tuple> {
        let mut txn = db.begin().expect("begin");
        let mut rows = txn.scan(name).expect(name);
        txn.rollback().expect("rollback");
        rows.sort();
        rows
    }

    #[test]
    fn dump_roundtrips_decimals_sums_tuples_and_relations() {
        let tmp = TempDir::new();
        let mut db = open(&tmp.0.join("a.rels"));
        db.execute_script(
            "TYPE Tree<T> UNION { Leaf { value T }, Node { left Tree<T>, right Tree<T> } };
             RELATION D { n DEC(10,2) } { KEY { n } };
             RELATION E { n DEC(20,0) } { KEY { n } };
             RELATION F { n DEC(20,18) } { KEY { n } };
             RELATION G { n DEC(20,19) } { KEY { n } };
             RELATION H { n DEC(19,19) } { KEY { n } };
             RELATION I { n Int } { KEY { n } };
             RELATION O { id Int, v Option<Int> } { KEY { id } };
             INSERT O RELATION {
               TUPLE { id 1, v Option<Int>::None },
               TUPLE { id 2, v Option<Int>::Some { value 1 } }
             };
             RELATION Nodes { id Int, t Tree<Int> } { KEY { id } };
             INSERT Nodes RELATION { TUPLE { id 1, t Tree<Int>::Leaf { value 1 } } };",
        )
        .expect("schema");
        {
            let mut txn = db.begin().expect("begin");
            for minor in [0, 12_345, -150] {
                txn.insert(
                    "D",
                    &Tuple::new(vec![Value::dec(minor, 10, 2).expect("dec")]),
                )
                .expect("D");
            }
            txn.insert(
                "E",
                &Tuple::new(vec![
                    Value::dec(10_000_000_000_000_000_000, 20, 0).expect("E"),
                ]),
            )
            .expect("E");
            txn.insert("F", &Tuple::new(vec![Value::dec(1, 20, 18).expect("F")]))
                .expect("F");
            for minor in [0, 1, -1, 10i128.pow(19)] {
                txn.insert(
                    "G",
                    &Tuple::new(vec![Value::dec(minor, 20, 19).expect("G")]),
                )
                .expect("G");
            }
            txn.insert("H", &Tuple::new(vec![Value::dec(1, 19, 19).expect("H")]))
                .expect("H");
            for value in [i64::MIN, -1, 0] {
                txn.insert("I", &Tuple::new(vec![Value::Int(value)]))
                    .expect("I");
            }
            txn.commit().expect("commit");
        }
        let script = db.dump().expect("dump");
        assert_eq!(db.dump().expect("second"), script);
        assert!(!script.contains("TYPE Option"));
        assert_eq!(script.matches("TYPE Tree").count(), 1);
        let mut loaded = open(&tmp.0.join("b.rels"));
        loaded.execute_script(&script).expect("load");
        assert_eq!(loaded.dump().expect("redump"), script);
        for name in ["D", "E", "F", "G", "H", "I", "O", "Nodes"] {
            let original = scan(&mut db, name);
            let copied = scan(&mut loaded, name);
            assert_eq!(copied, original, "{name}");
        }
        match &db.execute_script("TABLE_DEE;").expect("dee")[..] {
            [Outcome::Relation(rel)] => {
                assert_eq!(db.format_relation(rel).expect("format"), "TABLE_DEE");
            }
            other => panic!("dee, got {other:?}"),
        }
        match &db.execute_script("TABLE_DUM;").expect("dum")[..] {
            [Outcome::Relation(rel)] => {
                assert_eq!(db.format_relation(rel).expect("format"), "TABLE_DUM");
            }
            other => panic!("dum, got {other:?}"),
        }
        let inner = Heading::try_new(vec![(
            Ident::new("a").expect("a"),
            TypeRef::named(Ident::new("Int").expect("int")),
        )])
        .expect("inner");
        let heading = Heading::try_new(vec![(Ident::new("t").expect("t"), TypeRef::Tuple(inner))])
            .expect("heading");
        let relation = RelationValue::try_new(
            heading,
            [Tuple::new(vec![Value::Tuple(Tuple::new(vec![
                Value::Int(1),
            ]))])],
        )
        .expect("relation");
        let literal = db.format_relation(&relation).expect("tuple");
        assert_eq!(
            literal,
            "RELATION { t TUPLE { a Int } } { TUPLE { t TUPLE { a 1 } } }"
        );
        match &db
            .execute_script(&format!("{literal};"))
            .expect("reload tuple")[..]
        {
            [Outcome::Relation(reloaded)] => assert_eq!(reloaded, &relation),
            other => panic!("tuple literal, got {other:?}"),
        }
        let empty_inner = Heading::try_new(vec![(
            Ident::new("a").expect("a"),
            TypeRef::named(Ident::new("Int").expect("int")),
        )])
        .expect("empty inner");
        let rel_heading = Heading::try_new(vec![(
            Ident::new("r").expect("r"),
            TypeRef::Relation(empty_inner.clone()),
        )])
        .expect("rel heading");
        let empty_rel = RelationValue::try_new(empty_inner, []).expect("empty");
        let nested =
            RelationValue::try_new(rel_heading, [Tuple::new(vec![Value::Relation(empty_rel)])])
                .expect("nested");
        let nested_lit = db.format_relation(&nested).expect("nested");
        assert_eq!(
            nested_lit,
            "RELATION { r RELATION { a Int } } { TUPLE { r RELATION { a Int } { } } }"
        );
        match &db
            .execute_script(&format!("{nested_lit};"))
            .expect("reload nested")[..]
        {
            [Outcome::Relation(reloaded)] => assert_eq!(reloaded, &nested),
            other => panic!("relation literal, got {other:?}"),
        }
        assert!(script.contains("0.0000000000000000001"));
        assert!(script.contains("CAST("));
        drop(loaded);
        drop(db);
    }

    #[test]
    fn an_empty_database_dumps_an_empty_script() {
        let tmp = TempDir::new();
        let mut db = open(&tmp.0.join("empty.rels"));
        assert_eq!(db.dump().expect("dump"), "");
        drop(db);
    }
}
