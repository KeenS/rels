//! Execute catalog statements inside the open transaction.
//!
//! Each statement bumps `schema_version` once. A sum, and the first instantiation
//! of a closed application such as `Option<Int>`, are written in that statement.
//! A constraint on a generic template is a type error. A database constraint is
//! stored as a version-1 blob. The caller evaluates it after the statement.

use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};

use crate::ast::print::{bool_to_string, expr_to_string, statement_to_string};
use crate::ast::{
    BoolExpr, CaseArm, CaseBody, DropKind, IndexClause, IndexProperty, Literal, OperatorBody,
    OperatorReturn, Pattern, Program, ProjectList, RelExpr, RelationDef, ScalarExpr, Statement,
    TypeDef, VariantDef,
};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::MAX_CATALOG_OBJECTS;
use crate::logical::{
    Bound, BoundBool, BoundCaseArm, BoundCaseBody, BoundKind, BoundPattern, BoundScalar,
    CatalogSnapshot, Decl, Instantiation, Op, OpKind, Operator, RelId, RelKind, StoredRel, TypeEnv,
    bind_constraint, bind_database_constraint, bind_query, check_operator, decode_op, decode_pred,
    encode_op, encode_pred, lower,
};
use crate::parse::{parse_bool, parse_expr, parse_type_only};
use crate::storage::btree;
use crate::storage::hash;
use crate::storage::page::Page0;
use crate::storage::pager::Pager;
use crate::storage::vfs::Storage;
use crate::value::{Heading, Ident, Tuple, TypeRef, Value};

use super::bootstrap::{catalog_delete_row, catalog_rows, catalog_write};
use super::layout::spell_type;
use super::mutate::{IndexSpec, backfill_index, create_base, release_base_refs};

const TYPE_TABLES: [&str; 6] = [
    "sys.ScalarTypes",
    "sys.TypeConstraints",
    "sys.TypeParams",
    "sys.TypeArgs",
    "sys.Variants",
    "sys.VariantFields",
];

/// Rebuild the scalar-type map from the catalog. `Dec(p,s)` rows are not decls.
pub(crate) fn load_type_env<S: Storage>(pager: &mut Pager<S>) -> Result<TypeEnv> {
    let next = pager.header()?.next_type_id;
    let mut env = TypeEnv::new();
    env.set_next_type_id(next);
    let scalars = catalog_rows(pager, "sys.ScalarTypes")?;
    let params = catalog_rows(pager, "sys.TypeParams")?;
    let variants = catalog_rows(pager, "sys.Variants")?;
    let fields = catalog_rows(pager, "sys.VariantFields")?;
    let constraints = catalog_rows(pager, "sys.TypeConstraints")?;

    let mut decls = Vec::new();
    let mut insts = Vec::new();
    for row in &scalars {
        let name = text_of(row, 0)?;
        if matches!(name.as_str(), "Bool" | "Int" | "Text" | "Bytes" | "Option") {
            continue;
        }
        if matches!(parse_type_only(&name), Ok(TypeRef::Dec { .. })) {
            continue;
        }
        if text_of(row, 4)?.is_empty() {
            decls.push(row);
        } else {
            insts.push(row);
        }
    }
    decls.sort_by_key(|row| int_at(row, 1));
    for row in decls {
        let name = text_of(row, 0)?;
        let type_id = u32::try_from(int_field(row, 1)?).map_err(|_| corrupt("catalog type"))?;
        let constraint = constraint_expr(&constraints, &name)?;
        let ident = Ident::new(&name).map_err(|_| corrupt("catalog type"))?;
        let def = if text_of(row, 2)? == "union" {
            TypeDef::Union {
                name: ident,
                params: params_of(&params, &name)?,
                variants: variants_of(&variants, &fields, &name)?,
                constraint,
            }
        } else {
            TypeDef::Possrep {
                name: ident,
                rep: rep_type(&text_of(row, 2)?, int_field(row, 5)?, int_field(row, 6)?)?,
                constraint,
            }
        };
        env.define_at(&def, type_id)?;
    }
    for row in insts {
        let name = text_of(row, 0)?;
        let type_id = u32::try_from(int_field(row, 1)?).map_err(|_| corrupt("catalog type"))?;
        let key = parse_type_only(&name).map_err(|_| corrupt("catalog type"))?;
        env.restore_instantiation(
            key,
            Instantiation {
                type_id,
                variants: variants_of(&variants, &fields, &name)?,
                constraint: constraint_expr(&constraints, &name)?,
            },
        );
    }
    Ok(env)
}

pub(crate) fn execute_statement<S: Storage>(
    pager: &mut Pager<S>,
    statement: &Statement,
) -> Result<()> {
    match statement {
        Statement::TypeDef(def) => execute_type(pager, def),
        Statement::RelationDef(def) => execute_relation(pager, def),
        Statement::ViewDef { name, query } => execute_view(pager, name, query),
        Statement::OperatorDef {
            name,
            params,
            returns,
            body,
        } => execute_operator(pager, statement, name, params, returns, body),
        Statement::IndexDef {
            name,
            rel,
            attrs,
            clause,
        } => execute_index(pager, name, rel, attrs, clause),
        Statement::ConstraintDef { name, pred } => execute_constraint(pager, name, pred),
        Statement::Drop { kind, name } => execute_drop(pager, *kind, name),
        Statement::RenameRelation { from, to } => execute_rename(pager, from, to),
        Statement::SetUserVersion(version) => execute_user_version(pager, *version),
        Statement::CheckDatabase => Err(unsupported("check")),
        Statement::Explain(_) => Err(unsupported("explain")),
        Statement::Writes(_) => Err(unsupported("write")),
        Statement::Expr(_) => Err(unsupported("query")),
    }
}

fn execute_type<S: Storage>(pager: &mut Pager<S>, def: &TypeDef) -> Result<()> {
    reserved(type_name(def))?;
    let mut env = load_type_env(pager)?;
    let (old_decls, old_insts) = snapshot(&env);
    env.define(def)?;
    intern_decl_fields(&mut env, def)?;
    close_insts(&mut env)?;
    let bound = match type_constraint(def) {
        Some(pred) => Some(bind_constraint(&mut env, &constraint_type(def), pred)?),
        None => None,
    };
    close_insts(&mut env)?;
    let mut decs = BTreeSet::new();
    collect_env_decs(&env, &old_decls, &old_insts, &mut decs);
    if let Some(pred) = type_constraint(def) {
        collect_bool_decs(pred, &mut decs);
    }
    let mut rows = take_dec_rows(pager, &mut env, &decs)?;
    append_new_types(&mut rows, &env, &old_decls, &old_insts)?;
    if let Some(pred) = type_constraint(def) {
        let Some(bound) = bound else {
            return Err(internal("constraint"));
        };
        rows.push((
            "sys.TypeConstraints",
            vec![
                text(type_name(def).as_str()),
                Value::Bytes(encode_pred(&bound)?),
                text(&bool_to_string(pred)),
            ],
        ));
    }
    write_rows(pager, rows)?;
    let next = env.next_type_id();
    update_header(pager, |header| {
        header.next_type_id = next;
        bump_version(header)
    })
}

fn execute_relation<S: Storage>(pager: &mut Pager<S>, def: &RelationDef) -> Result<()> {
    reserved(&def.name)?;
    if def.attrs.is_empty() {
        return Err(Error::type_error("a relation needs an attribute"));
    }
    if def.keys.is_empty() {
        return Err(Error::type_error("a relation needs a key"));
    }
    let mut seen = BTreeSet::new();
    for (attr, _) in &def.attrs {
        if !seen.insert(attr) {
            return Err(Error::type_error(format!("duplicate attribute `{attr}`")));
        }
    }
    for key in &def.keys {
        if key.is_empty() {
            return Err(Error::type_error("a key needs an attribute"));
        }
        let mut used = BTreeSet::new();
        for attr in key {
            if !def.attrs.iter().any(|(name, _)| name == attr) {
                return Err(Error::type_error(format!("unknown attribute `{attr}`")));
            }
            if !used.insert(attr) {
                return Err(Error::type_error(format!("duplicate attribute `{attr}`")));
            }
        }
    }
    if relation_kind(pager, def.name.as_str())?.is_some() {
        return Err(Error::type_error(format!(
            "relation `{}` already exists",
            def.name
        )));
    }
    let mut secondary_names = Vec::new();
    for index in 1..def.keys.len() {
        let index_name = format!("{}_key_{index}", def.name.as_str());
        Ident::new(&index_name)?;
        secondary_names.push(index_name);
    }

    let mut env = load_type_env(pager)?;
    let (old_decls, old_insts) = snapshot(&env);
    for (_, ty) in &def.attrs {
        env.intern_type(ty)?;
    }
    close_insts(&mut env)?;
    let mut decs = BTreeSet::new();
    collect_env_decs(&env, &old_decls, &old_insts, &mut decs);
    for (_, ty) in &def.attrs {
        collect_type_decs(ty, &mut decs);
    }
    let mut rows = take_dec_rows(pager, &mut env, &decs)?;
    append_new_types(&mut rows, &env, &old_decls, &old_insts)?;
    write_rows(pager, rows)?;
    let next = env.next_type_id();
    update_header(pager, |header| {
        header.next_type_id = next;
        Ok(())
    })?;

    let type_names: Vec<String> = def.attrs.iter().map(|(_, ty)| spell_type(ty)).collect();
    let attrs: Vec<(&str, &str)> = def
        .attrs
        .iter()
        .zip(&type_names)
        .map(|((name, _), ty)| (name.as_str(), ty.as_str()))
        .collect();
    let key: Vec<&str> = def.keys[0].iter().map(Ident::as_str).collect();
    let secondary_attrs: Vec<Vec<String>> = def.keys[1..]
        .iter()
        .map(|key| key.iter().map(|attr| attr.as_str().to_owned()).collect())
        .collect();
    let attr_refs: Vec<Vec<&str>> = secondary_attrs
        .iter()
        .map(|attrs| attrs.iter().map(String::as_str).collect())
        .collect();
    let specs: Vec<IndexSpec<'_>> = secondary_names
        .iter()
        .zip(&attr_refs)
        .map(|(name, attrs)| IndexSpec {
            name: name.as_str(),
            attrs: attrs.as_slice(),
            unique: true,
        })
        .collect();
    create_base(pager, def.name.as_str(), &attrs, &key, &specs)?;

    let mut key_rows = Vec::new();
    for (index, key) in def.keys.iter().enumerate().skip(1) {
        let key_name = format!("key_{index}");
        key_rows.push((
            "sys.Keys",
            vec![
                text(def.name.as_str()),
                text(&key_name),
                Value::Bool(false),
                int(as_i64(index)?),
            ],
        ));
        for (position, attr) in key.iter().enumerate() {
            key_rows.push((
                "sys.KeyAttrs",
                vec![
                    text(def.name.as_str()),
                    text(&key_name),
                    int(as_i64(position)?),
                    text(attr.as_str()),
                ],
            ));
        }
    }
    write_rows(pager, key_rows)
}

fn execute_view<S: Storage>(pager: &mut Pager<S>, name: &Ident, query: &RelExpr) -> Result<()> {
    reserved(name)?;
    if relation_kind(pager, name.as_str())?.is_some() {
        return Err(Error::type_error(format!(
            "relation `{name}` already exists"
        )));
    }
    let mut snap = load_snapshot(pager)?;
    let (old_decls, old_insts) = snapshot(&snap.types);
    let bound = bind_query(&mut snap, query)?;
    close_insts(&mut snap.types)?;
    let blob = encode_op(&lower(&bound)?)?;
    let src = expr_to_string(query);
    let mut decs = BTreeSet::new();
    collect_env_decs(&snap.types, &old_decls, &old_insts, &mut decs);
    collect_expr_decs(query, &mut decs);
    let mut rows = take_dec_rows(pager, &mut snap.types, &decs)?;
    append_new_types(&mut rows, &snap.types, &old_decls, &old_insts)?;
    let rel_id = pager.header()?.next_rel_id;
    fits(rel_id)?;
    rows.push((
        "sys.Relations",
        vec![
            text(name.as_str()),
            int(i64::from(rel_id)),
            text("view"),
            int(0),
        ],
    ));
    rows.push((
        "sys.Views",
        vec![text(name.as_str()), Value::Bytes(blob), text(&src)],
    ));
    write_rows(pager, rows)?;
    let next = snap.types.next_type_id();
    update_header(pager, |header| {
        header.next_type_id = next;
        header.next_rel_id = header
            .next_rel_id
            .checked_add(1)
            .ok_or_else(|| internal("catalog id"))?;
        bump_version(header)
    })
}

fn execute_operator<S: Storage>(
    pager: &mut Pager<S>,
    statement: &Statement,
    name: &Ident,
    params: &[(Ident, TypeRef)],
    returns: &OperatorReturn,
    body: &OperatorBody,
) -> Result<()> {
    reserved(name)?;
    let mut snap = load_snapshot(pager)?;
    if snap.operators.contains_key(name) {
        return Err(Error::type_error(format!(
            "operator `{name}` already exists"
        )));
    }
    if operator_clashes_with_type(&snap.types, name) {
        return Err(Error::type_error(format!(
            "operator `{name}` clashes with a type"
        )));
    }
    let (old_decls, old_insts) = snapshot(&snap.types);
    for (_, ty) in params {
        snap.types.intern_type(ty)?;
    }
    match returns {
        OperatorReturn::Scalar(ty) => snap.types.intern_type(ty)?,
        OperatorReturn::Relation(heading) => snap.types.intern_heading(heading)?,
    }
    snap.operators.insert(
        name.clone(),
        Operator {
            params: params.to_vec(),
            returns: returns.clone(),
            body: body.clone(),
        },
    );
    check_operator(&mut snap, name)?;
    close_insts(&mut snap.types)?;
    let mut decs = BTreeSet::new();
    collect_env_decs(&snap.types, &old_decls, &old_insts, &mut decs);
    for (_, ty) in params {
        collect_type_decs(ty, &mut decs);
    }
    match returns {
        OperatorReturn::Scalar(ty) => collect_type_decs(ty, &mut decs),
        OperatorReturn::Relation(heading) => {
            for attr in heading.attrs() {
                collect_type_decs(&attr.ty, &mut decs);
            }
        }
    }
    match body {
        OperatorBody::Scalar(expr) => collect_scalar_decs(expr, &mut decs),
        OperatorBody::Bool(expr) => collect_bool_decs(expr, &mut decs),
        OperatorBody::Rel(expr) => collect_expr_decs(expr, &mut decs),
    }
    let mut rows = take_dec_rows(pager, &mut snap.types, &decs)?;
    append_new_types(&mut rows, &snap.types, &old_decls, &old_insts)?;
    write_rows(pager, rows)?;
    ensure_operators(pager)?;
    // The column matches a view, but execution reparses `src` and never decodes these bytes.
    let src = format!("{};", statement_to_string(statement));
    catalog_write(
        pager,
        vec![(
            "sys.Operators",
            vec![
                text(name.as_str()),
                Value::Bytes(src.as_bytes().to_vec()),
                text(&src),
            ],
        )],
    )?;
    let next = snap.types.next_type_id();
    update_header(pager, |header| {
        header.next_type_id = next;
        bump_version(header)
    })
}

/// Create `sys.Operators` on a file whose page-0 slot is still zero.
///
/// The root is stored after the metadata write. `catalog_write` rewrites every
/// root from the trees it loaded, and a zero slot would otherwise replace it.
fn ensure_operators<S: Storage>(pager: &mut Pager<S>) -> Result<()> {
    if pager.header()?.roots.operators != 0 {
        return Ok(());
    }
    let root = btree::create(pager)?;
    let header = pager.header()?;
    let rel_id = header.next_rel_id;
    let index_id = header.next_index_id;
    fits(rel_id)?;
    fits(index_id)?;
    let root_page = i64::from(root);
    catalog_write(
        pager,
        vec![
            (
                "sys.Relations",
                vec![
                    text("sys.Operators"),
                    int(i64::from(rel_id)),
                    text("system"),
                    int(root_page),
                ],
            ),
            (
                "sys.Attributes",
                vec![text("sys.Operators"), text("name"), text("Text"), int(0)],
            ),
            (
                "sys.Attributes",
                vec![text("sys.Operators"), text("bound"), text("Bytes"), int(1)],
            ),
            (
                "sys.Attributes",
                vec![text("sys.Operators"), text("src"), text("Text"), int(2)],
            ),
            (
                "sys.Keys",
                vec![
                    text("sys.Operators"),
                    text("key_0"),
                    Value::Bool(true),
                    int(0),
                ],
            ),
            (
                "sys.KeyAttrs",
                vec![text("sys.Operators"), text("key_0"), int(0), text("name")],
            ),
            (
                "sys.Indexes",
                vec![
                    text("sys.Operators_key_0"),
                    int(i64::from(index_id)),
                    text("sys.Operators"),
                    int(root_page),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Bool(false),
                ],
            ),
            (
                "sys.IndexAttrs",
                vec![text("sys.Operators_key_0"), int(0), text("name")],
            ),
        ],
    )?;
    update_header(pager, |header| {
        header.roots.operators = root;
        header.next_rel_id = header
            .next_rel_id
            .checked_add(1)
            .ok_or_else(|| internal("catalog id"))?;
        header.next_index_id = header
            .next_index_id
            .checked_add(1)
            .ok_or_else(|| internal("catalog id"))?;
        Ok(())
    })
}

fn operator_clashes_with_type(types: &TypeEnv, name: &Ident) -> bool {
    matches!(name.as_str(), "Bool" | "Int" | "Text" | "Bytes" | "Option")
        || types.decls.contains_key(name)
}

fn execute_index<S: Storage>(
    pager: &mut Pager<S>,
    name: &Ident,
    rel: &Ident,
    attrs: &[Ident],
    clause: &IndexClause,
) -> Result<()> {
    let (distinct, sort) = index_form(clause)?;
    reserved(name)?;
    reserved(rel)?;
    require_base(pager, rel.as_str())?;
    if row_named(pager, "sys.Indexes", 0, name.as_str())? {
        return Err(Error::type_error(format!("index `{name}` already exists")));
    }
    if attrs.is_empty() {
        return Err(Error::type_error("an index needs an attribute"));
    }
    let heading = attribute_names(pager, rel.as_str())?;
    let mut seen = BTreeSet::new();
    for attr in attrs {
        if !heading.iter().any(|name| name == attr.as_str()) {
            return Err(Error::type_error(format!("unknown attribute `{attr}`")));
        }
        if !seen.insert(attr.as_str()) {
            return Err(Error::type_error(format!("duplicate attribute `{attr}`")));
        }
    }
    if distinct {
        reject_distinct_key(pager, rel.as_str(), attrs)?;
    }
    let index_id = pager.header()?.next_index_id;
    fits(index_id)?;
    let root = if distinct {
        hash::create(pager)?
    } else {
        btree::create(pager)?
    };
    let mut rows = vec![(
        "sys.Indexes",
        vec![
            text(name.as_str()),
            int(i64::from(index_id)),
            text(rel.as_str()),
            int(i64::from(root)),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(sort),
        ],
    )];
    for (position, attr) in attrs.iter().enumerate() {
        rows.push((
            "sys.IndexAttrs",
            vec![
                text(name.as_str()),
                int(as_i64(position)?),
                text(attr.as_str()),
            ],
        ));
    }
    write_rows(pager, rows)?;
    update_header(pager, |header| {
        header.next_index_id = header
            .next_index_id
            .checked_add(1)
            .ok_or_else(|| internal("catalog id"))?;
        bump_version(header)
    })?;
    backfill_index(pager, name.as_str())
}

/// `(distinct, sort)`. A bare index is neither. Other `BY` clauses fail before any page is written.
fn index_form(clause: &IndexClause) -> Result<(bool, bool)> {
    let IndexClause::Named { property, method } = clause else {
        return Ok((false, false));
    };
    let upper = method.to_ascii_uppercase();
    match (property, upper.as_str()) {
        (Some(IndexProperty::Distinct), "HASH") => Ok((true, false)),
        (Some(IndexProperty::Sort), "BTREE") => Ok((false, true)),
        (Some(IndexProperty::Sort), "HASH") => Err(Error::type_error(
            "representation \"HASH\" does not provide SORT",
        )),
        (Some(IndexProperty::Distinct), "BTREE") => Err(Error::type_error(
            "representation \"BTREE\" does not provide DISTINCT",
        )),
        _ => Err(Error::new(
            ErrorKind::Unsupported("index representation"),
            format!("index representation \"{upper}\" is not implemented"),
        )),
    }
}

fn reject_distinct_key<S: Storage>(pager: &mut Pager<S>, rel: &str, attrs: &[Ident]) -> Result<()> {
    let keys = catalog_rows(pager, "sys.Keys")?;
    let key_attrs = catalog_rows(pager, "sys.KeyAttrs")?;
    let mut specs = Vec::new();
    for row in &keys {
        if text_of(row, 0)? != rel {
            continue;
        }
        specs.push((int_field(row, 3)?, text_of(row, 1)?));
    }
    specs.sort_by_key(|(position, _)| *position);
    let covered: BTreeSet<&str> = attrs.iter().map(Ident::as_str).collect();
    for (_, key_name) in specs {
        let mut names = Vec::new();
        for row in &key_attrs {
            if text_of(row, 0)? != rel || text_of(row, 1)? != key_name {
                continue;
            }
            names.push(text_of(row, 3)?);
        }
        if names.is_empty() {
            return Err(corrupt("catalog key"));
        }
        if names.iter().all(|name| covered.contains(name.as_str())) {
            return Err(Error::type_error(format!(
                "distinct index contains key `{key_name}`"
            )));
        }
    }
    Ok(())
}

fn execute_constraint<S: Storage>(
    pager: &mut Pager<S>,
    name: &Ident,
    pred: &BoolExpr,
) -> Result<()> {
    reserved(name)?;
    if row_named(pager, "sys.Constraints", 0, name.as_str())? {
        return Err(Error::type_error(format!(
            "constraint `{name}` already exists"
        )));
    }
    let mut snap = load_snapshot(pager)?;
    let (old_decls, old_insts) = snapshot(&snap.types);
    let bound = bind_database_constraint(&mut snap, pred)?;
    close_insts(&mut snap.types)?;
    let blob = encode_pred(&bound)?;
    let src = bool_to_string(pred);
    let constraint_id = pager.header()?.next_constraint_id;
    fits(constraint_id)?;
    let mut decs = BTreeSet::new();
    collect_env_decs(&snap.types, &old_decls, &old_insts, &mut decs);
    collect_bool_decs(pred, &mut decs);
    let mut rows = take_dec_rows(pager, &mut snap.types, &decs)?;
    append_new_types(&mut rows, &snap.types, &old_decls, &old_insts)?;
    rows.push((
        "sys.Constraints",
        vec![
            text(name.as_str()),
            int(i64::from(constraint_id)),
            Value::Bytes(blob),
            text(&src),
        ],
    ));
    write_rows(pager, rows)?;
    let next = snap.types.next_type_id();
    update_header(pager, |header| {
        header.next_type_id = next;
        header.next_constraint_id = header
            .next_constraint_id
            .checked_add(1)
            .ok_or_else(|| internal("catalog id"))?;
        bump_version(header)
    })
}

fn execute_drop<S: Storage>(pager: &mut Pager<S>, kind: DropKind, name: &Ident) -> Result<()> {
    reserved(name)?;
    match kind {
        DropKind::Relation => drop_relation(pager, name),
        DropKind::View => drop_view(pager, name),
        DropKind::Index => drop_index(pager, name),
        DropKind::Constraint => drop_constraint(pager, name),
        DropKind::Type => drop_type(pager, name),
        DropKind::Operator => drop_operator(pager, name),
    }
}

fn execute_rename<S: Storage>(pager: &mut Pager<S>, from: &Ident, to: &Ident) -> Result<()> {
    reserved(to)?;
    match relation_kind(pager, from.as_str())? {
        Some(kind) if kind == "base" => {}
        Some(_) => {
            return Err(Error::type_error(format!(
                "relation `{from}` is not a base relation"
            )));
        }
        None => return Err(Error::type_error(format!("unknown relation `{from}`"))),
    }
    if relation_kind(pager, to.as_str())?.is_some() {
        return Err(Error::type_error(format!("relation `{to}` already exists")));
    }
    retarget(pager, "sys.Relations", 0, from.as_str(), to.as_str())?;
    retarget(pager, "sys.Attributes", 0, from.as_str(), to.as_str())?;
    retarget(pager, "sys.Keys", 0, from.as_str(), to.as_str())?;
    retarget(pager, "sys.KeyAttrs", 0, from.as_str(), to.as_str())?;
    retarget(pager, "sys.Indexes", 2, from.as_str(), to.as_str())?;
    bump_schema(pager)
}

fn execute_user_version<S: Storage>(pager: &mut Pager<S>, version: i64) -> Result<()> {
    let version = u64::try_from(version)
        .map_err(|_| Error::type_error("USER_VERSION must be non-negative"))?;
    update_header(pager, |header| {
        header.user_version = version;
        bump_version(header)
    })
}

fn drop_relation<S: Storage>(pager: &mut Pager<S>, name: &Ident) -> Result<()> {
    let Some(kind) = relation_kind(pager, name.as_str())? else {
        return Err(Error::type_error(format!("unknown relation `{name}`")));
    };
    if kind == "view" {
        return Err(Error::type_error(format!("relation `{name}` is a view")));
    }
    if kind != "base" {
        return Err(Error::type_error(format!(
            "relation `{name}` is not a base relation"
        )));
    }
    let rel_id = relation_id(pager, name.as_str())?;
    if relation_referenced(pager, rel_id)? {
        return Err(Error::type_error(format!(
            "relation `{name}` is still used"
        )));
    }
    let mut roots = Vec::new();
    let mut index_names = Vec::new();
    for row in catalog_rows(pager, "sys.Indexes")? {
        if text_of(&row, 2)? != name.as_str() {
            continue;
        }
        let root = u32::try_from(int_field(&row, 3)?).map_err(|_| corrupt("catalog root"))?;
        if root == 0 {
            return Err(corrupt("catalog root"));
        }
        roots.push(root);
        index_names.push(text_of(&row, 0)?);
    }
    release_base_refs(pager, name.as_str())?;
    let mut seen = HashSet::new();
    for root in roots {
        if seen.insert(root) {
            btree::destroy(pager, root)?;
        }
    }
    for index in &index_names {
        delete_where(pager, "sys.IndexAttrs", 0, index)?;
    }
    delete_where(pager, "sys.Indexes", 2, name.as_str())?;
    delete_where(pager, "sys.Attributes", 0, name.as_str())?;
    delete_where(pager, "sys.Keys", 0, name.as_str())?;
    delete_where(pager, "sys.KeyAttrs", 0, name.as_str())?;
    delete_where(pager, "sys.Relations", 0, name.as_str())?;
    bump_schema(pager)
}

fn drop_view<S: Storage>(pager: &mut Pager<S>, name: &Ident) -> Result<()> {
    match relation_kind(pager, name.as_str())? {
        Some(kind) if kind == "view" => {}
        Some(_) => {
            return Err(Error::type_error(format!(
                "relation `{name}` is not a view"
            )));
        }
        None => return Err(Error::type_error(format!("unknown view `{name}`"))),
    }
    delete_where(pager, "sys.Relations", 0, name.as_str())?;
    delete_where(pager, "sys.Views", 0, name.as_str())?;
    bump_schema(pager)
}

fn drop_index<S: Storage>(pager: &mut Pager<S>, name: &Ident) -> Result<()> {
    let rows = catalog_rows(pager, "sys.Indexes")?;
    let Some(row) = rows.iter().find(|row| text_is(row, 0, name.as_str())) else {
        return Err(Error::type_error(format!("unknown index `{name}`")));
    };
    if bool_field(row, 5)? {
        return Err(Error::type_error(format!("index `{name}` is clustered")));
    }
    let root = u32::try_from(int_field(row, 3)?).map_err(|_| corrupt("catalog root"))?;
    if root == 0 {
        return Err(corrupt("catalog root"));
    }
    let values = row.values().to_vec();
    btree::destroy(pager, root)?;
    delete_where(pager, "sys.IndexAttrs", 0, name.as_str())?;
    catalog_delete_row(pager, "sys.Indexes", values)?;
    bump_schema(pager)
}

fn drop_constraint<S: Storage>(pager: &mut Pager<S>, name: &Ident) -> Result<()> {
    let rows = catalog_rows(pager, "sys.Constraints")?;
    let Some(row) = rows.iter().find(|row| text_is(row, 0, name.as_str())) else {
        return Err(Error::type_error(format!("unknown constraint `{name}`")));
    };
    catalog_delete_row(pager, "sys.Constraints", row.values().to_vec())?;
    bump_schema(pager)
}

fn drop_operator<S: Storage>(pager: &mut Pager<S>, name: &Ident) -> Result<()> {
    let rows = catalog_rows(pager, "sys.Operators")?;
    let Some(row) = rows.iter().find(|row| text_is(row, 0, name.as_str())) else {
        return Err(Error::type_error(format!("unknown operator `{name}`")));
    };
    if operator_is_used(pager, name)? {
        return Err(Error::type_error(format!(
            "operator `{name}` is still used"
        )));
    }
    catalog_delete_row(pager, "sys.Operators", row.values().to_vec())?;
    bump_schema(pager)
}

fn operator_is_used<S: Storage>(pager: &mut Pager<S>, name: &Ident) -> Result<bool> {
    let mut targets = BTreeSet::new();
    targets.insert(name.as_str().to_owned());
    for row in catalog_rows(pager, "sys.Views")? {
        let expr = parse_expr(&text_of(&row, 2)?).map_err(|_| corrupt("catalog view"))?;
        if expr_mentions(&expr, &targets) {
            return Ok(true);
        }
    }
    for row in catalog_rows(pager, "sys.Constraints")? {
        let expr = parse_bool(&text_of(&row, 2)?).map_err(|_| corrupt("catalog constraint"))?;
        if bool_mentions(&expr, &targets) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn drop_type<S: Storage>(pager: &mut Pager<S>, name: &Ident) -> Result<()> {
    if matches!(name.as_str(), "Bool" | "Int" | "Text" | "Bytes" | "Option") {
        return Err(Error::type_error(format!(
            "type `{name}` cannot be dropped"
        )));
    }
    let scalars = catalog_rows(pager, "sys.ScalarTypes")?;
    if !scalars.iter().any(|row| text_is(row, 0, name.as_str())) {
        return Err(Error::type_error(format!("unknown type `{name}`")));
    }
    let mut targets = BTreeSet::new();
    targets.insert(name.as_str().to_owned());
    for row in &scalars {
        if text_of(row, 4)? == name.as_str() {
            targets.insert(text_of(row, 0)?);
        }
    }
    if type_is_used(pager, &targets)? {
        return Err(Error::type_error(format!("type `{name}` is still used")));
    }
    for table in TYPE_TABLES {
        delete_names(pager, table, &targets)?;
    }
    bump_schema(pager)
}

fn type_is_used<S: Storage>(pager: &mut Pager<S>, targets: &BTreeSet<String>) -> Result<bool> {
    for row in catalog_rows(pager, "sys.Attributes")? {
        if spell_mentions(&text_of(&row, 2)?, targets)? {
            return Ok(true);
        }
    }
    for row in catalog_rows(pager, "sys.VariantFields")? {
        if targets.contains(&text_of(&row, 0)?) || text_of(&row, 5)? == "param" {
            continue;
        }
        if spell_mentions(&text_of(&row, 4)?, targets)? {
            return Ok(true);
        }
    }
    for row in catalog_rows(pager, "sys.TypeConstraints")? {
        if targets.contains(&text_of(&row, 0)?) {
            continue;
        }
        let expr = parse_bool(&text_of(&row, 2)?).map_err(|_| corrupt("catalog constraint"))?;
        if bool_mentions(&expr, targets) {
            return Ok(true);
        }
    }
    for row in catalog_rows(pager, "sys.Views")? {
        let expr = parse_expr(&text_of(&row, 2)?).map_err(|_| corrupt("catalog view"))?;
        if expr_mentions(&expr, targets) {
            return Ok(true);
        }
    }
    for row in catalog_rows(pager, "sys.TypeArgs")? {
        if targets.contains(&text_of(&row, 0)?) {
            continue;
        }
        if spell_mentions(&text_of(&row, 2)?, targets)? {
            return Ok(true);
        }
    }
    for row in catalog_rows(pager, "sys.ScalarTypes")? {
        let name = text_of(&row, 0)?;
        if targets.contains(&name)
            || matches!(name.as_str(), "Bool" | "Int" | "Text" | "Bytes" | "Option")
        {
            continue;
        }
        if matches!(parse_type_only(&name), Ok(ty) if ty_mentions(&ty, targets)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn relation_referenced<S: Storage>(pager: &mut Pager<S>, rel: RelId) -> Result<bool> {
    for row in catalog_rows(pager, "sys.Views")? {
        let op = decode_op(&bytes_field(&row, 1)?)?;
        if op_mentions(&op, rel) {
            return Ok(true);
        }
    }
    for row in catalog_rows(pager, "sys.Constraints")? {
        let pred = decode_pred(&bytes_field(&row, 2)?)?;
        if pred_mentions(&pred, rel) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn load_snapshot<S: Storage>(pager: &mut Pager<S>) -> Result<CatalogSnapshot> {
    let mut snap = CatalogSnapshot {
        rels: std::collections::BTreeMap::new(),
        types: load_type_env(pager)?,
        params: Vec::new(),
        operators: std::collections::BTreeMap::new(),
    };
    let relations = catalog_rows(pager, "sys.Relations")?;
    let attributes = catalog_rows(pager, "sys.Attributes")?;
    let keys = catalog_rows(pager, "sys.Keys")?;
    let key_attrs = catalog_rows(pager, "sys.KeyAttrs")?;
    let view_rows = catalog_rows(pager, "sys.Views")?;
    let mut pending = Vec::new();
    for row in &relations {
        let name = text_of(row, 0)?;
        let rel_id = u32::try_from(int_field(row, 1)?).map_err(|_| corrupt("catalog relation"))?;
        match text_of(row, 2)?.as_str() {
            "view" => pending.push(PendingView {
                name: Ident::new(&name).map_err(|_| corrupt("catalog relation"))?,
                rel_id,
                src: view_src(&view_rows, &name)?,
            }),
            "base" => {
                let heading = heading_of(&attributes, &name)?;
                let ident = Ident::new(&name).map_err(|_| corrupt("catalog relation"))?;
                snap.rels.insert(
                    ident,
                    StoredRel {
                        id: RelId(rel_id),
                        heading,
                        kind: RelKind::Base,
                        view: None,
                        keys: declared_keys(&attributes, &keys, &key_attrs, &name)?,
                    },
                );
            }
            "system" => {
                let heading = heading_of(&attributes, &name)?;
                let ident = Ident::new(&name).map_err(|_| corrupt("catalog relation"))?;
                snap.rels.insert(
                    ident,
                    StoredRel {
                        id: RelId(rel_id),
                        heading,
                        kind: RelKind::System,
                        view: None,
                        keys: declared_keys(&attributes, &keys, &key_attrs, &name)?,
                    },
                );
            }
            _ => return Err(corrupt("catalog relation")),
        }
    }
    load_operators(pager, &mut snap)?;
    while !pending.is_empty() {
        let mut next = Vec::new();
        let mut progress = false;
        let mut last = None;
        for view in pending {
            let expr = parse_expr(&view.src).map_err(|_| corrupt("catalog view"))?;
            match bind_query(&mut snap, &expr) {
                Ok(bound) => {
                    snap.rels.insert(
                        view.name,
                        StoredRel {
                            id: RelId(view.rel_id),
                            heading: bound.heading,
                            kind: RelKind::View,
                            view: Some(expr),
                            keys: Vec::new(),
                        },
                    );
                    progress = true;
                }
                Err(err) => {
                    last = Some(err);
                    next.push(view);
                }
            }
        }
        if !progress {
            return Err(match last {
                Some(err) => err,
                None => corrupt("catalog view"),
            });
        }
        pending = next;
    }
    Ok(snap)
}

struct PendingView {
    name: Ident,
    rel_id: u32,
    src: String,
}

fn declared_keys(
    attributes: &[Tuple],
    keys: &[Tuple],
    key_attrs: &[Tuple],
    rel: &str,
) -> Result<Vec<Vec<u16>>> {
    let heading = heading_of(attributes, rel)?;
    declared_keys_heading(&heading, keys, key_attrs, rel)
}

fn declared_keys_heading(
    heading: &Heading,
    keys: &[Tuple],
    key_attrs: &[Tuple],
    rel: &str,
) -> Result<Vec<Vec<u16>>> {
    let mut specs = Vec::new();
    for row in keys {
        if text_of(row, 0)? != rel {
            continue;
        }
        specs.push((int_field(row, 3)?, text_of(row, 1)?));
    }
    specs.sort_by_key(|(position, _)| *position);
    let mut out = Vec::new();
    for (_, key_name) in specs {
        let mut parts = Vec::new();
        for row in key_attrs {
            if text_of(row, 0)? != rel || text_of(row, 1)? != key_name {
                continue;
            }
            parts.push((
                usize::try_from(int_field(row, 2)?).map_err(|_| corrupt("catalog key"))?,
                text_of(row, 3)?,
            ));
        }
        let names = by_position(parts)?;
        if names.is_empty() {
            return Err(corrupt("catalog key"));
        }
        let mut ordinals = Vec::new();
        for name in names {
            let ident = Ident::new(&name).map_err(|_| corrupt("catalog key"))?;
            let Some(attr) = heading.get(&ident) else {
                return Err(corrupt("catalog key"));
            };
            ordinals.push(attr.ordinal);
        }
        out.push(ordinals);
    }
    if out.is_empty() {
        return Err(corrupt("catalog key"));
    }
    Ok(out)
}

fn heading_of(attributes: &[Tuple], rel: &str) -> Result<Heading> {
    let mut parts = Vec::new();
    for row in attributes {
        if text_of(row, 0)? != rel {
            continue;
        }
        parts.push((
            usize::try_from(int_field(row, 3)?).map_err(|_| corrupt("catalog attribute"))?,
            (
                Ident::new(text_of(row, 1)?).map_err(|_| corrupt("catalog attribute"))?,
                parse_type_only(&text_of(row, 2)?).map_err(|_| corrupt("catalog type"))?,
            ),
        ));
    }
    let pairs = by_position(parts)?;
    if pairs.is_empty() {
        return Err(corrupt("catalog attribute"));
    }
    Heading::try_new(pairs).map_err(|_| corrupt("catalog attribute"))
}

fn view_src(views: &[Tuple], name: &str) -> Result<String> {
    for row in views {
        if text_of(row, 0)? == name {
            return text_of(row, 2);
        }
    }
    Err(corrupt("catalog view"))
}

fn snapshot(env: &TypeEnv) -> (HashSet<Ident>, HashSet<TypeRef>) {
    (
        env.decls.keys().cloned().collect(),
        env.inst.keys().cloned().collect(),
    )
}

fn intern_decl_fields(env: &mut TypeEnv, def: &TypeDef) -> Result<()> {
    let TypeDef::Union {
        params, variants, ..
    } = def
    else {
        return Ok(());
    };
    for variant in variants {
        for (_, ty) in &variant.fields {
            if mentions_param(ty, params) {
                continue;
            }
            env.intern_type(ty)?;
        }
    }
    Ok(())
}

fn close_insts(env: &mut TypeEnv) -> Result<()> {
    for _ in 0..32 {
        let mut pending = Vec::new();
        for inst in env.inst.values() {
            for variant in &inst.variants {
                for (_, ty) in &variant.fields {
                    pending.push(ty.clone());
                }
            }
        }
        let before = env.inst.len();
        for ty in &pending {
            env.intern_type(ty)?;
        }
        if env.inst.len() == before {
            return Ok(());
        }
    }
    Err(Error::new(
        ErrorKind::Limits(LimitKind::Depth),
        "type application is nested too deeply",
    ))
}

fn mentions_param(ty: &TypeRef, params: &[Ident]) -> bool {
    match ty {
        TypeRef::Dec { .. } => false,
        TypeRef::Tuple(heading) | TypeRef::Relation(heading) => heading
            .attrs()
            .iter()
            .any(|attr| mentions_param(&attr.ty, params)),
        TypeRef::Named { name, args } => {
            (args.is_empty() && params.iter().any(|param| param == name))
                || args.iter().any(|arg| mentions_param(arg, params))
        }
    }
}

fn append_new_types(
    rows: &mut Vec<(&'static str, Vec<Value>)>,
    env: &TypeEnv,
    old_decls: &HashSet<Ident>,
    old_insts: &HashSet<TypeRef>,
) -> Result<()> {
    for (name, decl) in &env.decls {
        if old_decls.contains(name) {
            continue;
        }
        append_decl(rows, name, decl)?;
    }
    for (key, inst) in &env.inst {
        if old_insts.contains(key) || decl_inst(env, key) {
            continue;
        }
        append_inst(rows, key, inst)?;
    }
    Ok(())
}

fn decl_inst(env: &TypeEnv, key: &TypeRef) -> bool {
    match key {
        TypeRef::Named { name, args } if args.is_empty() => env.decls.contains_key(name),
        _ => false,
    }
}

fn append_decl(
    rows: &mut Vec<(&'static str, Vec<Value>)>,
    name: &Ident,
    decl: &Decl,
) -> Result<()> {
    match decl {
        Decl::Possrep(decl) => {
            let (rep, precision, scale) = rep_columns(&decl.rep)?;
            rows.push((
                "sys.ScalarTypes",
                scalar_row(name.as_str(), decl.type_id, rep, 0, "", precision, scale)?,
            ));
        }
        Decl::Sum(decl) => {
            rows.push((
                "sys.ScalarTypes",
                scalar_row(
                    name.as_str(),
                    decl.type_id,
                    "union",
                    decl.params.len(),
                    "",
                    0,
                    0,
                )?,
            ));
            for (position, param) in decl.params.iter().enumerate() {
                rows.push((
                    "sys.TypeParams",
                    vec![
                        text(name.as_str()),
                        int(as_i64(position)?),
                        text(param.as_str()),
                    ],
                ));
            }
            append_variants(rows, name.as_str(), &decl.variants, &decl.params)?;
        }
    }
    Ok(())
}

fn append_inst(
    rows: &mut Vec<(&'static str, Vec<Value>)>,
    key: &TypeRef,
    inst: &Instantiation,
) -> Result<()> {
    let TypeRef::Named { name, args } = key else {
        return Err(internal("instantiation"));
    };
    let spell = spell_type(key);
    rows.push((
        "sys.ScalarTypes",
        scalar_row(&spell, inst.type_id, "union", 0, name.as_str(), 0, 0)?,
    ));
    for (position, arg) in args.iter().enumerate() {
        rows.push((
            "sys.TypeArgs",
            vec![text(&spell), int(as_i64(position)?), text(&spell_type(arg))],
        ));
    }
    append_variants(rows, &spell, &inst.variants, &[])
}

fn append_variants(
    rows: &mut Vec<(&'static str, Vec<Value>)>,
    type_name: &str,
    variants: &[VariantDef],
    params: &[Ident],
) -> Result<()> {
    for (ordinal, variant) in variants.iter().enumerate() {
        rows.push((
            "sys.Variants",
            vec![
                text(type_name),
                text(variant.name.as_str()),
                int(as_i64(ordinal)?),
            ],
        ));
        for (position, (field, ty)) in variant.fields.iter().enumerate() {
            let (field_type, kind) = field_record(ty, params);
            rows.push((
                "sys.VariantFields",
                vec![
                    text(type_name),
                    text(variant.name.as_str()),
                    int(as_i64(position)?),
                    text(field.as_str()),
                    text(&field_type),
                    text(kind),
                ],
            ));
        }
    }
    Ok(())
}

fn field_record(ty: &TypeRef, params: &[Ident]) -> (String, &'static str) {
    if let TypeRef::Named { name, args } = ty
        && args.is_empty()
        && params.iter().any(|param| param == name)
    {
        (name.as_str().to_owned(), "param")
    } else {
        (spell_type(ty), "type")
    }
}

fn take_dec_rows<S: Storage>(
    pager: &mut Pager<S>,
    env: &mut TypeEnv,
    decs: &BTreeSet<(u8, u8)>,
) -> Result<Vec<(&'static str, Vec<Value>)>> {
    type_room(env.next_type_id())?;
    let known = known_decs(pager)?;
    let mut rows = Vec::new();
    for (precision, scale) in decs {
        if known.contains(&(*precision, *scale)) {
            continue;
        }
        let id = env.alloc_type_id()?;
        let name = format!("Dec({precision},{scale})");
        rows.push((
            "sys.ScalarTypes",
            scalar_row(
                &name,
                id,
                "dec",
                0,
                "",
                i64::from(*precision),
                i64::from(*scale),
            )?,
        ));
    }
    type_room(env.next_type_id())?;
    Ok(rows)
}

fn known_decs<S: Storage>(pager: &mut Pager<S>) -> Result<BTreeSet<(u8, u8)>> {
    let mut known = BTreeSet::new();
    for row in catalog_rows(pager, "sys.ScalarTypes")? {
        if let Ok(TypeRef::Dec { precision, scale }) = parse_type_only(&text_of(&row, 0)?) {
            known.insert((precision, scale));
        }
    }
    Ok(known)
}

fn collect_env_decs(
    env: &TypeEnv,
    old_decls: &HashSet<Ident>,
    old_insts: &HashSet<TypeRef>,
    out: &mut BTreeSet<(u8, u8)>,
) {
    for (name, decl) in &env.decls {
        if old_decls.contains(name) {
            continue;
        }
        match decl {
            Decl::Possrep(decl) => {
                collect_type_decs(&decl.rep, out);
                if let Some(pred) = &decl.constraint {
                    collect_bool_decs(pred, out);
                }
            }
            Decl::Sum(decl) => {
                for variant in &decl.variants {
                    for (_, ty) in &variant.fields {
                        collect_type_decs(ty, out);
                    }
                }
                if let Some(pred) = &decl.constraint {
                    collect_bool_decs(pred, out);
                }
            }
        }
    }
    for (key, inst) in &env.inst {
        if old_insts.contains(key) {
            continue;
        }
        collect_type_decs(key, out);
        for variant in &inst.variants {
            for (_, ty) in &variant.fields {
                collect_type_decs(ty, out);
            }
        }
    }
}

fn collect_type_decs(ty: &TypeRef, out: &mut BTreeSet<(u8, u8)>) {
    match ty {
        TypeRef::Dec { precision, scale } => {
            out.insert((*precision, *scale));
        }
        TypeRef::Named { args, .. } => {
            for arg in args {
                collect_type_decs(arg, out);
            }
        }
        TypeRef::Tuple(heading) | TypeRef::Relation(heading) => {
            for attr in heading.attrs() {
                collect_type_decs(&attr.ty, out);
            }
        }
    }
}

fn load_operators<S: Storage>(pager: &mut Pager<S>, snap: &mut CatalogSnapshot) -> Result<()> {
    for row in catalog_rows(pager, "sys.Operators")? {
        let name = Ident::new(&text_of(&row, 0)?).map_err(|_| corrupt("catalog operator"))?;
        let src = text_of(&row, 2)?;
        let program = Program::parse(&src).map_err(|_| corrupt("catalog operator"))?;
        let [statement] = program.statements.as_slice() else {
            return Err(corrupt("catalog operator"));
        };
        let Statement::OperatorDef {
            name: def_name,
            params,
            returns,
            body,
        } = statement
        else {
            return Err(corrupt("catalog operator"));
        };
        if def_name != &name {
            return Err(corrupt("catalog operator"));
        }
        if snap
            .operators
            .insert(
                name,
                Operator {
                    params: params.clone(),
                    returns: returns.clone(),
                    body: body.clone(),
                },
            )
            .is_some()
        {
            return Err(corrupt("catalog operator"));
        }
    }
    Ok(())
}

fn collect_scalar_decs(expr: &ScalarExpr, out: &mut BTreeSet<(u8, u8)>) {
    walk_scalar(expr, &mut |site| {
        if let Site::Ty(ty) = site {
            collect_type_decs(ty, out);
        }
    });
}

fn collect_bool_decs(expr: &BoolExpr, out: &mut BTreeSet<(u8, u8)>) {
    walk_bool(expr, &mut |site| {
        if let Site::Ty(ty) = site {
            collect_type_decs(ty, out);
        }
    });
}

fn collect_expr_decs(expr: &RelExpr, out: &mut BTreeSet<(u8, u8)>) {
    walk_expr(expr, &mut |site| {
        if let Site::Ty(ty) = site {
            collect_type_decs(ty, out);
        }
    });
}

fn type_name(def: &TypeDef) -> &Ident {
    match def {
        TypeDef::Possrep { name, .. } | TypeDef::Union { name, .. } => name,
    }
}

fn type_constraint(def: &TypeDef) -> Option<&BoolExpr> {
    match def {
        TypeDef::Possrep { constraint, .. } | TypeDef::Union { constraint, .. } => {
            constraint.as_ref()
        }
    }
}

fn constraint_type(def: &TypeDef) -> TypeRef {
    match def {
        TypeDef::Possrep { rep, .. } => rep.clone(),
        TypeDef::Union { name, .. } => TypeRef::named(name.clone()),
    }
}

fn rep_columns(ty: &TypeRef) -> Result<(&'static str, i64, i64)> {
    match ty {
        TypeRef::Named { name, args } if args.is_empty() => match name.as_str() {
            "Bool" => Ok(("bool", 0, 0)),
            "Int" => Ok(("int", 0, 0)),
            "Text" => Ok(("text", 0, 0)),
            "Bytes" => Ok(("bytes", 0, 0)),
            _ => Err(internal("possrep rep")),
        },
        TypeRef::Dec { precision, scale } => Ok(("dec", i64::from(*precision), i64::from(*scale))),
        _ => Err(internal("possrep rep")),
    }
}

fn rep_type(rep: &str, precision: i64, scale: i64) -> Result<TypeRef> {
    match rep {
        "bool" => Ok(TypeRef::named(Ident::builtin("Bool"))),
        "int" => Ok(TypeRef::named(Ident::builtin("Int"))),
        "text" => Ok(TypeRef::named(Ident::builtin("Text"))),
        "bytes" => Ok(TypeRef::named(Ident::builtin("Bytes"))),
        "dec" => {
            let precision = u8::try_from(precision).map_err(|_| corrupt("catalog type"))?;
            let scale = u8::try_from(scale).map_err(|_| corrupt("catalog type"))?;
            TypeRef::dec(precision, scale).map_err(|_| corrupt("catalog type"))
        }
        _ => Err(corrupt("catalog type")),
    }
}

fn scalar_row(
    name: &str,
    type_id: u32,
    rep: &str,
    arity: usize,
    template: &str,
    precision: i64,
    scale: i64,
) -> Result<Vec<Value>> {
    Ok(vec![
        text(name),
        int(i64::from(type_id)),
        text(rep),
        int(as_i64(arity)?),
        text(template),
        int(precision),
        int(scale),
    ])
}

fn params_of(rows: &[Tuple], type_name: &str) -> Result<Vec<Ident>> {
    let mut parts = Vec::new();
    for row in rows {
        if text_of(row, 0)? != type_name {
            continue;
        }
        parts.push((
            usize::try_from(int_field(row, 1)?).map_err(|_| corrupt("catalog type"))?,
            Ident::new(text_of(row, 2)?).map_err(|_| corrupt("catalog type"))?,
        ));
    }
    by_position(parts)
}

fn variants_of(variants: &[Tuple], fields: &[Tuple], type_name: &str) -> Result<Vec<VariantDef>> {
    let mut parts = Vec::new();
    for row in variants {
        if text_of(row, 0)? != type_name {
            continue;
        }
        let variant = text_of(row, 1)?;
        parts.push((
            usize::try_from(int_field(row, 2)?).map_err(|_| corrupt("catalog variant"))?,
            VariantDef {
                name: Ident::new(&variant).map_err(|_| corrupt("catalog variant"))?,
                fields: fields_of(fields, type_name, &variant)?,
            },
        ));
    }
    if parts.is_empty() {
        return Err(corrupt("catalog variant"));
    }
    by_position(parts)
}

fn fields_of(rows: &[Tuple], type_name: &str, variant: &str) -> Result<Vec<(Ident, TypeRef)>> {
    let mut parts = Vec::new();
    for row in rows {
        if text_of(row, 0)? != type_name || text_of(row, 1)? != variant {
            continue;
        }
        let kind = text_of(row, 5)?;
        let field_type = text_of(row, 4)?;
        let ty = if kind == "param" {
            TypeRef::named(Ident::new(field_type).map_err(|_| corrupt("catalog field"))?)
        } else if kind == "type" {
            parse_type_only(&field_type).map_err(|_| corrupt("catalog type"))?
        } else {
            return Err(corrupt("catalog field"));
        };
        parts.push((
            usize::try_from(int_field(row, 2)?).map_err(|_| corrupt("catalog field"))?,
            (
                Ident::new(text_of(row, 3)?).map_err(|_| corrupt("catalog field"))?,
                ty,
            ),
        ));
    }
    by_position(parts)
}

fn constraint_expr(rows: &[Tuple], type_name: &str) -> Result<Option<BoolExpr>> {
    let mut found = None;
    for row in rows {
        if text_of(row, 0)? != type_name {
            continue;
        }
        if found.is_some() {
            return Err(corrupt("catalog constraint"));
        }
        let src = text_of(row, 2)?;
        if src.is_empty() {
            return Err(corrupt("catalog constraint"));
        }
        found = Some(parse_bool(&src).map_err(|_| corrupt("catalog constraint"))?);
    }
    Ok(found)
}

fn relation_kind<S: Storage>(pager: &mut Pager<S>, name: &str) -> Result<Option<String>> {
    for row in catalog_rows(pager, "sys.Relations")? {
        if text_of(&row, 0)? == name {
            return Ok(Some(text_of(&row, 2)?));
        }
    }
    Ok(None)
}

fn relation_id<S: Storage>(pager: &mut Pager<S>, name: &str) -> Result<RelId> {
    for row in catalog_rows(pager, "sys.Relations")? {
        if text_of(&row, 0)? == name {
            let id = u32::try_from(int_field(&row, 1)?).map_err(|_| corrupt("catalog relation"))?;
            return Ok(RelId(id));
        }
    }
    Err(Error::type_error(format!("unknown relation `{name}`")))
}

fn require_base<S: Storage>(pager: &mut Pager<S>, name: &str) -> Result<()> {
    match relation_kind(pager, name)? {
        Some(kind) if kind == "base" => Ok(()),
        Some(_) => Err(Error::type_error(format!(
            "relation `{name}` is not a base relation"
        ))),
        None => Err(Error::type_error(format!("unknown relation `{name}`"))),
    }
}

fn attribute_names<S: Storage>(pager: &mut Pager<S>, rel: &str) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    for row in catalog_rows(pager, "sys.Attributes")? {
        if text_of(&row, 0)? != rel {
            continue;
        }
        parts.push((
            usize::try_from(int_field(&row, 3)?).map_err(|_| corrupt("catalog attribute"))?,
            text_of(&row, 1)?,
        ));
    }
    by_position(parts)
}

fn row_named<S: Storage>(
    pager: &mut Pager<S>,
    table: &str,
    column: usize,
    name: &str,
) -> Result<bool> {
    for row in catalog_rows(pager, table)? {
        if text_of(&row, column)? == name {
            return Ok(true);
        }
    }
    Ok(false)
}

fn retarget<S: Storage>(
    pager: &mut Pager<S>,
    table: &str,
    column: usize,
    from: &str,
    to: &str,
) -> Result<()> {
    let rows = catalog_rows(pager, table)?;
    let mut edits = Vec::new();
    for row in rows {
        if text_of(&row, column)? != from {
            continue;
        }
        let mut updated = row.values().to_vec();
        updated[column] = text(to);
        edits.push((row.values().to_vec(), updated));
    }
    for (old, new) in edits {
        catalog_delete_row(pager, table, old)?;
        catalog_write(pager, vec![(table, new)])?;
    }
    Ok(())
}

fn delete_where<S: Storage>(
    pager: &mut Pager<S>,
    table: &str,
    column: usize,
    name: &str,
) -> Result<()> {
    let rows = catalog_rows(pager, table)?;
    let doomed: Vec<Vec<Value>> = rows
        .into_iter()
        .filter(|row| text_is(row, column, name))
        .map(|row| row.values().to_vec())
        .collect();
    for values in doomed {
        catalog_delete_row(pager, table, values)?;
    }
    Ok(())
}

fn delete_names<S: Storage>(
    pager: &mut Pager<S>,
    table: &str,
    names: &BTreeSet<String>,
) -> Result<()> {
    let rows = catalog_rows(pager, table)?;
    let doomed: Vec<Vec<Value>> = rows
        .into_iter()
        .filter(
            |row| matches!(row.values().first(), Some(Value::Text(name)) if names.contains(name)),
        )
        .map(|row| row.values().to_vec())
        .collect();
    for values in doomed {
        catalog_delete_row(pager, table, values)?;
    }
    Ok(())
}

fn write_rows<S: Storage>(
    pager: &mut Pager<S>,
    rows: Vec<(&'static str, Vec<Value>)>,
) -> Result<()> {
    if rows.is_empty() {
        Ok(())
    } else {
        catalog_write(pager, rows)
    }
}

fn update_header<S: Storage>(
    pager: &mut Pager<S>,
    edit: impl FnOnce(&mut Page0) -> Result<()>,
) -> Result<()> {
    let mut header = pager.header()?;
    edit(&mut header)?;
    pager.write_page(0, header.encode()?)
}

fn bump_schema<S: Storage>(pager: &mut Pager<S>) -> Result<()> {
    update_header(pager, bump_version)
}

fn bump_version(header: &mut Page0) -> Result<()> {
    header.schema_version = header
        .schema_version
        .checked_add(1)
        .ok_or_else(|| internal("schema version"))?;
    Ok(())
}

fn fits(next: u32) -> Result<()> {
    let ceiling = 14u32
        .checked_add(MAX_CATALOG_OBJECTS)
        .ok_or_else(|| internal("catalog id"))?;
    if (1..=ceiling).contains(&next) {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::Limits(LimitKind::Relations),
            "catalog object cap",
        ))
    }
}

fn type_room(next: u32) -> Result<()> {
    let ceiling = 14u32
        .checked_add(MAX_CATALOG_OBJECTS)
        .ok_or_else(|| internal("catalog id"))?;
    if next <= ceiling.saturating_add(1) {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::Limits(LimitKind::Relations),
            "catalog object cap",
        ))
    }
}

fn reserved(name: &Ident) -> Result<()> {
    if name.as_str().starts_with("sys.") {
        Err(Error::type_error(format!("name `{name}` is reserved")))
    } else {
        Ok(())
    }
}

fn by_position<T>(mut parts: Vec<(usize, T)>) -> Result<Vec<T>> {
    parts.sort_by_key(|(position, _)| *position);
    let mut out = Vec::with_capacity(parts.len());
    for (expected, (position, item)) in parts.into_iter().enumerate() {
        if position != expected {
            return Err(corrupt("catalog row"));
        }
        out.push(item);
    }
    Ok(out)
}

fn text_is(tuple: &Tuple, index: usize, name: &str) -> bool {
    matches!(tuple.values().get(index), Some(Value::Text(value)) if value == name)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn text_of(tuple: &Tuple, index: usize) -> Result<String> {
    match tuple.values().get(index) {
        Some(Value::Text(value)) => Ok(value.clone()),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn int(value: i64) -> Value {
    Value::Int(value)
}

fn int_at(tuple: &Tuple, index: usize) -> i64 {
    match tuple.values().get(index) {
        Some(Value::Int(value)) => *value,
        _ => i64::MAX,
    }
}

fn int_field(tuple: &Tuple, index: usize) -> Result<i64> {
    match tuple.values().get(index) {
        Some(Value::Int(value)) => Ok(*value),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn bool_field(tuple: &Tuple, index: usize) -> Result<bool> {
    match tuple.values().get(index) {
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn bytes_field(tuple: &Tuple, index: usize) -> Result<Vec<u8>> {
    match tuple.values().get(index) {
        Some(Value::Bytes(value)) => Ok(value.clone()),
        _ => Err(corrupt("catalog tuple")),
    }
}

fn as_i64(value: usize) -> Result<i64> {
    i64::try_from(value).map_err(|_| internal("catalog ordinal"))
}

fn corrupt(message: &'static str) -> Error {
    Error::new(ErrorKind::Corruption { page_id: None }, message)
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

fn unsupported(what: &'static str) -> Error {
    Error::new(
        ErrorKind::Unsupported(what),
        format!("{what} is not implemented"),
    )
}

/// A type occurrence. Names in type position are not attribute or relation names.
enum Site<'a> {
    Ty(&'a TypeRef),
    Name(&'a Ident),
}

fn spell_mentions(spell: &str, targets: &BTreeSet<String>) -> Result<bool> {
    if targets.contains(spell) {
        return Ok(true);
    }
    match parse_type_only(spell) {
        Ok(ty) => Ok(ty_mentions(&ty, targets)),
        Err(_) => Ok(false),
    }
}

fn ty_mentions(ty: &TypeRef, targets: &BTreeSet<String>) -> bool {
    match ty {
        TypeRef::Dec { .. } => false,
        TypeRef::Tuple(heading) | TypeRef::Relation(heading) => heading
            .attrs()
            .iter()
            .any(|attr| ty_mentions(&attr.ty, targets)),
        TypeRef::Named { name, args } => {
            targets.contains(name.as_str()) || args.iter().any(|arg| ty_mentions(arg, targets))
        }
    }
}

fn bool_mentions(expr: &BoolExpr, targets: &BTreeSet<String>) -> bool {
    mentions(targets, |visit| walk_bool(expr, visit))
}

fn expr_mentions(expr: &RelExpr, targets: &BTreeSet<String>) -> bool {
    mentions(targets, |visit| walk_expr(expr, visit))
}

fn mentions(
    targets: &BTreeSet<String>,
    walk: impl FnOnce(&mut dyn for<'a> FnMut(Site<'a>)),
) -> bool {
    let hit = Cell::new(false);
    walk(&mut |site| {
        let found = match site {
            Site::Ty(ty) => ty_mentions(ty, targets),
            Site::Name(name) => targets.contains(name.as_str()),
        };
        if found {
            hit.set(true);
        }
    });
    hit.get()
}

fn walk_expr(expr: &RelExpr, visit: &mut dyn for<'a> FnMut(Site<'a>)) {
    match expr {
        RelExpr::Var(_) | RelExpr::Dee | RelExpr::Dum | RelExpr::Current => {}
        RelExpr::Apply { name, args } => {
            visit(Site::Name(name));
            for arg in args {
                walk_scalar(arg, visit);
            }
        }
        RelExpr::Literal { heading, tuples } => {
            if let Some(heading) = heading {
                walk_heading(heading, visit);
            }
            for tuple in tuples {
                for (_, scalar) in &tuple.fields {
                    walk_scalar(scalar, visit);
                }
            }
        }
        RelExpr::Let {
            name: _,
            value,
            body,
        } => {
            walk_expr(value, visit);
            walk_expr(body, visit);
        }
        RelExpr::Project { input, cols } => {
            walk_expr(input, visit);
            match cols {
                ProjectList::Only(_) | ProjectList::AllBut(_) => {}
            }
        }
        RelExpr::Rename { input, map: _ } => walk_expr(input, visit),
        RelExpr::Restrict { input, pred } => {
            walk_expr(input, visit);
            walk_bool(pred, visit);
        }
        RelExpr::Join(left, right)
        | RelExpr::Times(left, right)
        | RelExpr::Union(left, right)
        | RelExpr::Minus(left, right)
        | RelExpr::Intersect(left, right)
        | RelExpr::Matching(left, right)
        | RelExpr::NotMatching(left, right) => {
            walk_expr(left, visit);
            walk_expr(right, visit);
        }
        RelExpr::Extend { input, items } => {
            walk_expr(input, visit);
            for (_, scalar) in items {
                walk_scalar(scalar, visit);
            }
        }
        RelExpr::Summarize { input, by: _, aggs } => {
            walk_expr(input, visit);
            for agg in aggs {
                if let Some(arg) = &agg.arg {
                    walk_scalar(arg, visit);
                }
            }
        }
        RelExpr::Group {
            input,
            cols: _,
            as_name: _,
        }
        | RelExpr::Ungroup { input, attr: _ }
        | RelExpr::Wrap {
            input,
            cols: _,
            as_name: _,
        }
        | RelExpr::Unwrap { input, attr: _ }
        | RelExpr::TClose {
            input,
            from: _,
            to: _,
        } => walk_expr(input, visit),
        RelExpr::Top {
            input,
            from,
            to,
            by: _,
            ord: _,
        } => {
            walk_expr(input, visit);
            walk_scalar(from, visit);
            walk_scalar(to, visit);
        }
    }
}

fn walk_bool(expr: &BoolExpr, visit: &mut dyn for<'a> FnMut(Site<'a>)) {
    match expr {
        BoolExpr::Lit(_) => {}
        BoolExpr::Value(scalar) => walk_scalar(scalar, visit),
        BoolExpr::Not(inner) => walk_bool(inner, visit),
        BoolExpr::And(left, right) | BoolExpr::Or(left, right) => {
            walk_bool(left, visit);
            walk_bool(right, visit);
        }
        BoolExpr::Cmp(left, _, right) | BoolExpr::StartsWith(left, right) => {
            walk_scalar(left, visit);
            walk_scalar(right, visit);
        }
        BoolExpr::RelCmp(left, _, right) => {
            walk_expr(left, visit);
            walk_expr(right, visit);
        }
        BoolExpr::Exists(inner) => walk_expr(inner, visit),
        BoolExpr::Is {
            scrutinee,
            ty,
            args,
            variant: _,
        } => {
            walk_scalar(scrutinee, visit);
            visit(Site::Name(ty));
            for arg in args {
                visit(Site::Ty(arg));
            }
        }
        BoolExpr::Case { scrutinee, arms } => {
            walk_scalar(scrutinee, visit);
            for arm in arms {
                walk_arm(arm, visit);
            }
        }
    }
}

fn walk_scalar(expr: &ScalarExpr, visit: &mut dyn for<'a> FnMut(Site<'a>)) {
    match expr {
        ScalarExpr::Attr {
            qualifier: _,
            name: _,
        }
        | ScalarExpr::ParamPos(_)
        | ScalarExpr::ParamNamed(_) => {}
        ScalarExpr::Lit(lit) => match lit {
            Literal::Bool(_)
            | Literal::Int(_)
            | Literal::Text(_)
            | Literal::Bytes(_)
            | Literal::Dec { .. } => {}
        },
        ScalarExpr::Selector { ty, arg } => {
            visit(Site::Name(ty));
            walk_scalar(arg, visit);
        }
        ScalarExpr::Apply { name, args } => {
            visit(Site::Name(name));
            for arg in args {
                walk_scalar(arg, visit);
            }
        }
        ScalarExpr::The(arg) => walk_scalar(arg, visit),
        ScalarExpr::Cast { expr, ty } => {
            walk_scalar(expr, visit);
            visit(Site::Ty(ty));
        }
        ScalarExpr::Unary { op: _, expr } => walk_scalar(expr, visit),
        ScalarExpr::Binary { op: _, left, right } => {
            walk_scalar(left, visit);
            walk_scalar(right, visit);
        }
        ScalarExpr::If { cond, then_, else_ } => {
            walk_bool(cond, visit);
            walk_scalar(then_, visit);
            walk_scalar(else_, visit);
        }
        ScalarExpr::Construct {
            ty,
            args,
            variant: _,
            fields,
        } => {
            visit(Site::Name(ty));
            for arg in args {
                visit(Site::Ty(arg));
            }
            for (_, scalar) in fields {
                walk_scalar(scalar, visit);
            }
        }
        ScalarExpr::Case { scrutinee, arms } => {
            walk_scalar(scrutinee, visit);
            for arm in arms {
                walk_arm(arm, visit);
            }
        }
        ScalarExpr::Tuple(fields) => {
            for (_, scalar) in fields {
                walk_scalar(scalar, visit);
            }
        }
        ScalarExpr::Rel(expr) => walk_expr(expr, visit),
    }
}

fn walk_arm(arm: &CaseArm, visit: &mut dyn for<'a> FnMut(Site<'a>)) {
    walk_pattern(&arm.pattern, visit);
    if let Some(guard) = &arm.guard {
        walk_bool(guard, visit);
    }
    match &arm.body {
        CaseBody::Scalar(expr) => walk_scalar(expr, visit),
        CaseBody::Bool(expr) => walk_bool(expr, visit),
    }
}

fn walk_pattern(pattern: &Pattern, visit: &mut dyn for<'a> FnMut(Site<'a>)) {
    match pattern {
        Pattern::Wild | Pattern::Bind(_) => {}
        Pattern::Variant {
            ty,
            args,
            variant: _,
            fields,
        } => {
            visit(Site::Name(ty));
            for arg in args {
                visit(Site::Ty(arg));
            }
            for field in fields {
                if let Some(pat) = &field.pat {
                    walk_pattern(pat, visit);
                }
            }
        }
        Pattern::Tuple(fields) => {
            for field in fields {
                if let Some(pat) = &field.pat {
                    walk_pattern(pat, visit);
                }
            }
        }
    }
}

fn walk_heading(heading: &Heading, visit: &mut dyn for<'a> FnMut(Site<'a>)) {
    for attr in heading.attrs() {
        visit(Site::Ty(&attr.ty));
    }
}

fn op_mentions(op: &Op, rel: RelId) -> bool {
    match &op.kind {
        OpKind::Get { rel: id } => *id == rel,
        OpKind::Literal { rows } => rows
            .iter()
            .any(|row| row.iter().any(|scalar| scalar_mentions(scalar, rel))),
        OpKind::Dee | OpKind::Dum | OpKind::WithRef { slot: _ } => false,
        OpKind::Let { value, body } => op_mentions(value, rel) || op_mentions(body, rel),
        OpKind::Project { input, keep: _ } | OpKind::Rename { input } => op_mentions(input, rel),
        OpKind::Restrict { input, pred } => op_mentions(input, rel) || pred_mentions(pred, rel),
        OpKind::Join { left, right, on: _ }
        | OpKind::Times { left, right }
        | OpKind::Matching { left, right, on: _ }
        | OpKind::NotMatching { left, right, on: _ } => {
            op_mentions(left, rel) || op_mentions(right, rel)
        }
        OpKind::Union(left, right)
        | OpKind::Minus(left, right)
        | OpKind::Intersect(left, right) => op_mentions(left, rel) || op_mentions(right, rel),
        OpKind::Extend { input, items } => {
            op_mentions(input, rel) || items.iter().any(|item| scalar_mentions(item, rel))
        }
        OpKind::Summarize {
            input,
            group: _,
            aggs,
        } => {
            op_mentions(input, rel)
                || aggs.iter().any(|agg| {
                    agg.arg
                        .as_ref()
                        .is_some_and(|arg| scalar_mentions(arg, rel))
                })
        }
        OpKind::Group { input, cols: _ }
        | OpKind::TClose {
            input,
            from: _,
            to: _,
        }
        | OpKind::Ungroup { input, attr: _ }
        | OpKind::Wrap { input, cols: _ }
        | OpKind::Unwrap { input, attr: _ } => op_mentions(input, rel),
        OpKind::Top {
            input,
            from,
            to,
            by: _,
            ord: _,
        } => op_mentions(input, rel) || scalar_mentions(from, rel) || scalar_mentions(to, rel),
        OpKind::DeltaInsert { rel: id, input }
        | OpKind::DeltaUnion { rel: id, input }
        | OpKind::DeltaMinus { rel: id, input }
        | OpKind::Replace { rel: id, input } => *id == rel || op_mentions(input, rel),
        OpKind::DeltaDelete { rel: id, pred } => *id == rel || pred_mentions(pred, rel),
        OpKind::DeltaUpdate {
            rel: id,
            pred,
            sets,
        } => {
            *id == rel
                || pred_mentions(pred, rel)
                || sets.iter().any(|(_, expr)| scalar_mentions(expr, rel))
        }
        OpKind::MultiWrite { arms } => arms.iter().any(|arm| op_mentions(arm, rel)),
    }
}

fn pred_mentions(pred: &BoundBool, rel: RelId) -> bool {
    match pred {
        BoundBool::Lit(_) => false,
        BoundBool::Not(inner) => pred_mentions(inner, rel),
        BoundBool::And(left, right) | BoundBool::Or(left, right) => {
            pred_mentions(left, rel) || pred_mentions(right, rel)
        }
        BoundBool::Cmp(left, _, right) | BoundBool::StartsWith(left, right) => {
            scalar_mentions(left, rel) || scalar_mentions(right, rel)
        }
        BoundBool::RelCmp(left, _, right) => {
            bound_mentions(left, rel) || bound_mentions(right, rel)
        }
        BoundBool::Exists(inner) => bound_mentions(inner, rel),
        BoundBool::Is {
            scrutinee,
            type_id: _,
            variant_ord: _,
        } => scalar_mentions(scrutinee, rel),
        BoundBool::Case { scrutinee, arms } => {
            scalar_mentions(scrutinee, rel) || arms.iter().any(|arm| arm_mentions(arm, rel))
        }
    }
}

fn bound_mentions(bound: &Bound, rel: RelId) -> bool {
    match &bound.kind {
        BoundKind::Get { rel: id } => *id == rel,
        BoundKind::Literal { rows } => rows
            .iter()
            .any(|row| row.iter().any(|scalar| scalar_mentions(scalar, rel))),
        BoundKind::Dee | BoundKind::Dum | BoundKind::Image | BoundKind::WithRef { slot: _ } => {
            false
        }
        BoundKind::Let { value, body } => bound_mentions(value, rel) || bound_mentions(body, rel),
        BoundKind::Project { input, keep: _ } | BoundKind::Rename { input } => {
            bound_mentions(input, rel)
        }
        BoundKind::Restrict { input, pred } => {
            bound_mentions(input, rel) || pred_mentions(pred, rel)
        }
        BoundKind::Join { left, right, on: _ }
        | BoundKind::Times { left, right }
        | BoundKind::Matching { left, right, on: _ }
        | BoundKind::NotMatching { left, right, on: _ } => {
            bound_mentions(left, rel) || bound_mentions(right, rel)
        }
        BoundKind::Union(left, right)
        | BoundKind::Minus(left, right)
        | BoundKind::Intersect(left, right) => {
            bound_mentions(left, rel) || bound_mentions(right, rel)
        }
        BoundKind::Extend { input, items } => {
            bound_mentions(input, rel) || items.iter().any(|item| scalar_mentions(item, rel))
        }
        BoundKind::Summarize {
            input,
            group: _,
            aggs,
        } => {
            bound_mentions(input, rel)
                || aggs.iter().any(|agg| {
                    agg.arg
                        .as_ref()
                        .is_some_and(|arg| scalar_mentions(arg, rel))
                })
        }
        BoundKind::Group { input, cols: _ }
        | BoundKind::TClose {
            input,
            from: _,
            to: _,
        }
        | BoundKind::Ungroup { input, attr: _ }
        | BoundKind::Wrap { input, cols: _ }
        | BoundKind::Unwrap { input, attr: _ } => bound_mentions(input, rel),
        BoundKind::Top {
            input,
            from,
            to,
            by: _,
            ord: _,
        } => bound_mentions(input, rel) || scalar_mentions(from, rel) || scalar_mentions(to, rel),
        BoundKind::Insert { rel: id, input } | BoundKind::Assign { rel: id, input } => {
            *id == rel || bound_mentions(input, rel)
        }
        BoundKind::Delete { rel: id, pred } => *id == rel || pred_mentions(pred, rel),
        BoundKind::Update {
            rel: id,
            pred,
            sets,
        } => {
            *id == rel
                || pred_mentions(pred, rel)
                || sets.iter().any(|(_, expr)| scalar_mentions(expr, rel))
        }
        BoundKind::Writes { arms } => arms.iter().any(|arm| bound_mentions(arm, rel)),
    }
}

fn scalar_mentions(expr: &BoundScalar, rel: RelId) -> bool {
    match expr {
        BoundScalar::Attr(_) | BoundScalar::Lit(_) | BoundScalar::Param(_) => false,
        BoundScalar::Selector { type_id: _, arg } | BoundScalar::The(arg) => {
            scalar_mentions(arg, rel)
        }
        BoundScalar::Cast { ty: _, arg } => scalar_mentions(arg, rel),
        BoundScalar::Unary(_, arg) => scalar_mentions(arg, rel),
        BoundScalar::Binary(_, left, right) => {
            scalar_mentions(left, rel) || scalar_mentions(right, rel)
        }
        BoundScalar::If(cond, then_, else_) => {
            pred_mentions(cond, rel) || scalar_mentions(then_, rel) || scalar_mentions(else_, rel)
        }
        BoundScalar::Construct {
            type_id: _,
            variant_ord: _,
            fields,
        } => fields.iter().any(|field| scalar_mentions(field, rel)),
        BoundScalar::Case { scrutinee, arms } => {
            scalar_mentions(scrutinee, rel) || arms.iter().any(|arm| arm_mentions(arm, rel))
        }
        BoundScalar::Tuple { fields, .. } => fields.iter().any(|field| scalar_mentions(field, rel)),
        BoundScalar::Rel(inner) => bound_mentions(inner, rel),
    }
}

fn arm_mentions(arm: &BoundCaseArm, rel: RelId) -> bool {
    pattern_mentions(&arm.pattern)
        || arm
            .guard
            .as_ref()
            .is_some_and(|guard| pred_mentions(guard, rel))
        || match &arm.body {
            BoundCaseBody::Scalar(expr) => scalar_mentions(expr, rel),
            BoundCaseBody::Bool(expr) => pred_mentions(expr, rel),
        }
}

fn pattern_mentions(pattern: &BoundPattern) -> bool {
    match pattern {
        BoundPattern::Wild | BoundPattern::Bind(_) => false,
        BoundPattern::Variant {
            variant_ord: _,
            fields,
        }
        | BoundPattern::Tuple(fields) => fields.iter().any(|field| pattern_mentions(&field.pat)),
    }
}
