//! Scalar-type catalog: possreps, sums, and instantiations.
//!
//! `Option` is the built-in sum at type id 10. User types and instantiations
//! such as `Option<Int>` allocate from 100. A generic template is not itself
//! an instantiation.

use std::collections::{BTreeSet, HashMap};

use crate::ast::{BoolExpr, TypeDef, VariantDef};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::{MAX_TYPE_APP_DEPTH, MAX_TYPE_PARAMS};
use crate::value::{Heading, Ident, TypeRef};

const OPTION_TYPE_ID: u32 = 10;
const FIRST_USER_TYPE_ID: u32 = 100;

/// One declared possrep or sum template.
#[derive(Clone, Debug)]
pub(crate) enum Decl {
    Sum(SumDecl),
    Possrep(PossrepDecl),
}

/// A sum template. Monomorphic sums are also entered in [`TypeEnv::inst`].
#[derive(Clone, Debug)]
pub(crate) struct SumDecl {
    pub(crate) type_id: u32,
    pub(crate) params: Vec<Ident>,
    pub(crate) variants: Vec<VariantDef>,
    pub(crate) constraint: Option<BoolExpr>,
}

/// A possrep. The name is the key in [`TypeEnv::decls`].
#[derive(Clone, Debug)]
pub(crate) struct PossrepDecl {
    pub(crate) type_id: u32,
    pub(crate) rep: TypeRef,
    pub(crate) constraint: Option<BoolExpr>,
}

/// One monomorphic sum, either a template with no parameters or `Option<Int>`.
#[derive(Clone, Debug)]
pub(crate) struct Instantiation {
    pub(crate) type_id: u32,
    pub(crate) variants: Vec<VariantDef>,
    pub(crate) constraint: Option<BoolExpr>,
}

/// Types the binder and the oracle share. Instantiations survive for the life of the map.
#[derive(Clone, Debug)]
pub(crate) struct TypeEnv {
    pub(crate) decls: HashMap<Ident, Decl>,
    pub(crate) inst: HashMap<TypeRef, Instantiation>,
    pub(crate) ids: HashMap<u32, TypeRef>,
    next_type_id: u32,
}

impl TypeEnv {
    /// Built-in `Option<T>` and no user types.
    pub(crate) fn new() -> Self {
        let mut env = Self {
            decls: HashMap::new(),
            inst: HashMap::new(),
            ids: HashMap::new(),
            next_type_id: FIRST_USER_TYPE_ID,
        };
        env.install_option();
        env
    }

    /// Register a possrep or a sum. A generic template cannot carry a constraint.
    pub(crate) fn define(&mut self, def: &TypeDef) -> Result<()> {
        self.define_at_id(def, None)
    }

    /// Register `def` under an id already stored in the catalog.
    pub(crate) fn define_at(&mut self, def: &TypeDef, type_id: u32) -> Result<()> {
        self.define_at_id(def, Some(type_id))
    }

    /// Next id `define` will allocate. Catalog bootstrap leaves this at 100.
    pub(crate) fn next_type_id(&self) -> u32 {
        self.next_type_id
    }

    /// Continue allocation from the page-0 counter.
    pub(crate) fn set_next_type_id(&mut self, id: u32) {
        self.next_type_id = id;
    }

    /// Allocate one id. Decimal intern rows use this; they are not decls.
    pub(crate) fn alloc_type_id(&mut self) -> Result<u32> {
        self.alloc_id()
    }

    /// Put a stored instantiation back. `define_at` already covers a monomorphic sum.
    pub(crate) fn restore_instantiation(&mut self, key: TypeRef, inst: Instantiation) {
        self.ids.insert(inst.type_id, key.clone());
        self.inst.insert(key, inst);
    }

    fn define_at_id(&mut self, def: &TypeDef, fixed: Option<u32>) -> Result<()> {
        match def {
            TypeDef::Possrep {
                name,
                rep,
                constraint,
            } => self.define_possrep(name, rep, constraint.clone(), fixed),
            TypeDef::Union {
                name,
                params,
                variants,
                constraint,
            } => self.define_sum(name, params, variants, constraint.clone(), fixed),
        }
    }

    /// The instantiation of `name<args>`, creating it on first use.
    pub(crate) fn lookup_sum(&mut self, name: &Ident, args: &[TypeRef]) -> Result<Instantiation> {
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

    pub(crate) fn possrep(&self, name: &Ident) -> Result<PossrepDecl> {
        match self.decls.get(name) {
            Some(Decl::Possrep(decl)) => Ok(decl.clone()),
            Some(Decl::Sum(_)) => Err(type_err(format!("`{name}` is a sum"))),
            None => Err(type_err(format!("unknown type `{name}`"))),
        }
    }

    /// Possrep registered under `type_id`, with its name.
    pub(crate) fn possrep_by_id(&self, type_id: u32) -> Result<(Ident, PossrepDecl)> {
        for (name, decl) in &self.decls {
            if let Decl::Possrep(decl) = decl
                && decl.type_id == type_id
            {
                return Ok((name.clone(), decl.clone()));
            }
        }
        Err(type_err("unknown possrep"))
    }

    pub(crate) fn instantiation(&self, ty: &TypeRef) -> Option<&Instantiation> {
        self.inst.get(ty)
    }

    pub(crate) fn intern_heading(&mut self, heading: &Heading) -> Result<()> {
        for attr in heading.attrs() {
            self.intern_type(&attr.ty)?;
        }
        Ok(())
    }

    pub(crate) fn intern_type(&mut self, ty: &TypeRef) -> Result<()> {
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
        fixed: Option<u32>,
    ) -> Result<()> {
        self.reserve_name(name)?;
        if !is_rep(rep) {
            return Err(type_err(
                "a possrep representation is BOOL, INT, TEXT, BYTES, or DEC",
            ));
        }
        let type_id = self.take_id(fixed)?;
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
        fixed: Option<u32>,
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
        let type_id = self.take_id(fixed)?;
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

    fn take_id(&mut self, fixed: Option<u32>) -> Result<u32> {
        if let Some(id) = fixed {
            return Ok(id);
        }
        self.alloc_id()
    }

    fn alloc_id(&mut self) -> Result<u32> {
        let id = self.next_type_id;
        self.next_type_id = id.checked_add(1).ok_or_else(|| {
            Error::new(ErrorKind::Internal("type id"), "type id space is exhausted")
        })?;
        Ok(id)
    }
}

pub(crate) fn applied(name: Ident, args: &[TypeRef]) -> TypeRef {
    if args.is_empty() {
        TypeRef::named(name)
    } else {
        TypeRef::app(name, args.to_vec())
    }
}

pub(crate) fn app_depth(ty: &TypeRef) -> u32 {
    match ty {
        TypeRef::Named { args, .. } if args.is_empty() => 0,
        TypeRef::Named { args, .. } => 1 + max_u32(args.iter().map(app_depth)),
        TypeRef::Relation(heading) | TypeRef::Tuple(heading) => {
            max_u32(heading.attrs().iter().map(|attr| app_depth(&attr.ty)))
        }
        TypeRef::Dec { .. } => 0,
    }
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

fn max_u32(values: impl Iterator<Item = u32>) -> u32 {
    let mut max = 0;
    for value in values {
        if value > max {
            max = value;
        }
    }
    max
}

pub(crate) fn is_builtin(name: &Ident) -> bool {
    matches!(name.as_str(), "Bool" | "Int" | "Text" | "Bytes")
}

fn is_rep(ty: &TypeRef) -> bool {
    match ty {
        TypeRef::Dec { .. } => true,
        TypeRef::Named { name, args } if args.is_empty() => is_builtin(name),
        _ => false,
    }
}

fn type_err(message: impl Into<String>) -> Error {
    Error::type_error(message)
}
