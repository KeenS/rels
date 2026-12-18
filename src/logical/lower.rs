//! Lower sugar writes to delta operators. This pass runs before rewrite.
//!
//! `Insert` becomes `DeltaInsert`. `R := R UNION expr` becomes `DeltaUnion`, and
//! `R := R MINUS expr` becomes `DeltaMinus`. Any other assignment is `Replace`.
//! A hand-written union stays a union. Several arms become one `MultiWrite`.

#![cfg_attr(not(test), allow(dead_code))]

use std::collections::HashSet;

use crate::error::{Error, ErrorKind, Result};

use super::{Bound, BoundKind, Op, OpKind, RelId};

/// Lower one bound tree. Query arms are copied. Write arms become delta arms.
pub(crate) fn lower(bound: &Bound) -> Result<Op> {
    Ok(Op {
        heading: bound.heading.clone(),
        keys: bound.keys.clone(),
        kind: lower_kind(bound)?,
    })
}

fn lower_kind(bound: &Bound) -> Result<OpKind> {
    match &bound.kind {
        BoundKind::Get { rel } => Ok(OpKind::Get { rel: *rel }),
        BoundKind::Literal { rows } => Ok(OpKind::Literal { rows: rows.clone() }),
        BoundKind::Dee => Ok(OpKind::Dee),
        BoundKind::Dum => Ok(OpKind::Dum),
        BoundKind::Image => Err(Error::type_error("TUPLE needs a current tuple")),
        BoundKind::Let { value, body } => Ok(OpKind::Let {
            value: Box::new(lower(value)?),
            body: Box::new(lower(body)?),
        }),
        BoundKind::WithRef { slot } => Ok(OpKind::WithRef { slot: *slot }),
        BoundKind::Project { input, keep } => Ok(OpKind::Project {
            input: Box::new(lower(input)?),
            keep: keep.clone(),
        }),
        BoundKind::Restrict { input, pred } => Ok(OpKind::Restrict {
            input: Box::new(lower(input)?),
            pred: pred.clone(),
        }),
        BoundKind::Rename { input } => Ok(OpKind::Rename {
            input: Box::new(lower(input)?),
        }),
        BoundKind::Join { left, right, on } => Ok(OpKind::Join {
            left: Box::new(lower(left)?),
            right: Box::new(lower(right)?),
            on: on.clone(),
        }),
        BoundKind::Times { left, right } => Ok(OpKind::Times {
            left: Box::new(lower(left)?),
            right: Box::new(lower(right)?),
        }),
        BoundKind::Union(left, right) => Ok(OpKind::Union(
            Box::new(lower(left)?),
            Box::new(lower(right)?),
        )),
        BoundKind::Minus(left, right) => Ok(OpKind::Minus(
            Box::new(lower(left)?),
            Box::new(lower(right)?),
        )),
        BoundKind::Intersect(left, right) => Ok(OpKind::Intersect(
            Box::new(lower(left)?),
            Box::new(lower(right)?),
        )),
        BoundKind::Matching { left, right, on } => Ok(OpKind::Matching {
            left: Box::new(lower(left)?),
            right: Box::new(lower(right)?),
            on: on.clone(),
        }),
        BoundKind::NotMatching { left, right, on } => Ok(OpKind::NotMatching {
            left: Box::new(lower(left)?),
            right: Box::new(lower(right)?),
            on: on.clone(),
        }),
        BoundKind::Extend { input, items } => Ok(OpKind::Extend {
            input: Box::new(lower(input)?),
            items: items.clone(),
        }),
        BoundKind::TClose { input, from, to } => Ok(OpKind::TClose {
            input: Box::new(lower(input)?),
            from: *from,
            to: *to,
        }),
        BoundKind::Summarize { input, group, aggs } => Ok(OpKind::Summarize {
            input: Box::new(lower(input)?),
            group: group.clone(),
            aggs: aggs.clone(),
        }),
        BoundKind::Group { input, cols } => Ok(OpKind::Group {
            input: Box::new(lower(input)?),
            cols: cols.clone(),
        }),
        BoundKind::Ungroup { input, attr } => Ok(OpKind::Ungroup {
            input: Box::new(lower(input)?),
            attr: *attr,
        }),
        BoundKind::Wrap { input, cols } => Ok(OpKind::Wrap {
            input: Box::new(lower(input)?),
            cols: cols.clone(),
        }),
        BoundKind::Unwrap { input, attr } => Ok(OpKind::Unwrap {
            input: Box::new(lower(input)?),
            attr: *attr,
        }),
        BoundKind::Top {
            input,
            from,
            to,
            by,
            ord,
        } => Ok(OpKind::Top {
            input: Box::new(lower(input)?),
            from: from.clone(),
            to: to.clone(),
            by: by.clone(),
            ord: *ord,
        }),
        BoundKind::Insert { rel, input } => Ok(OpKind::DeltaInsert {
            rel: *rel,
            input: Box::new(lower(input)?),
        }),
        BoundKind::Delete { rel, pred } => Ok(OpKind::DeltaDelete {
            rel: *rel,
            pred: pred.clone(),
        }),
        BoundKind::Update { rel, pred, sets } => Ok(OpKind::DeltaUpdate {
            rel: *rel,
            pred: pred.clone(),
            sets: sets.clone(),
        }),
        BoundKind::Assign { rel, input } => lower_assign(*rel, input),
        BoundKind::Writes { arms } => lower_writes(arms),
    }
}

fn lower_assign(rel: RelId, input: &Bound) -> Result<OpKind> {
    if let BoundKind::Union(left, right) = &input.kind
        && is_target(left, rel)
    {
        return Ok(OpKind::DeltaUnion {
            rel,
            input: Box::new(lower(right)?),
        });
    }
    if let BoundKind::Minus(left, right) = &input.kind
        && is_target(left, rel)
    {
        return Ok(OpKind::DeltaMinus {
            rel,
            input: Box::new(lower(right)?),
        });
    }
    Ok(OpKind::Replace {
        rel,
        input: Box::new(lower(input)?),
    })
}

fn lower_writes(arms: &[Bound]) -> Result<OpKind> {
    let mut lowered = Vec::with_capacity(arms.len());
    let mut seen = HashSet::new();
    for arm in arms {
        let op = lower(arm)?;
        let Some(rel) = write_rel(&op.kind) else {
            return Err(internal("write target"));
        };
        if !seen.insert(rel) {
            return Err(Error::type_error("duplicate target"));
        }
        lowered.push(op);
    }
    Ok(OpKind::MultiWrite { arms: lowered })
}

fn is_target(bound: &Bound, rel: RelId) -> bool {
    matches!(bound.kind, BoundKind::Get { rel: id } if id == rel)
}

fn write_rel(kind: &OpKind) -> Option<RelId> {
    match kind {
        OpKind::DeltaInsert { rel, .. }
        | OpKind::DeltaUnion { rel, .. }
        | OpKind::DeltaMinus { rel, .. }
        | OpKind::DeltaDelete { rel, .. }
        | OpKind::DeltaUpdate { rel, .. }
        | OpKind::Replace { rel, .. } => Some(*rel),
        _ => None,
    }
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

#[cfg(test)]
mod tests {
    use super::lower;
    use crate::ast::{Statement, Write};
    use crate::builder::{self, TupleBuilder, lit_int, rel, relation};
    use crate::error::ErrorKind;
    use crate::logical::bind::{bind_query, bind_writes};
    use crate::logical::{
        Bound, BoundBool, BoundKind, CatalogSnapshot, OpKind, RelId, RelKind, StoredRel,
    };
    use crate::value::{Heading, Ident, TypeRef};

    fn id(name: &str) -> Ident {
        Ident::new(name).expect(name)
    }

    fn ints(names: &[&str]) -> Heading {
        Heading::try_new(
            names
                .iter()
                .map(|name| (id(name), TypeRef::named(Ident::builtin("Int"))))
                .collect(),
        )
        .expect("heading")
    }

    fn base(snap: &mut CatalogSnapshot, name: &str, heading: Heading) {
        let offset = u32::try_from(snap.rels.len()).expect("rel id");
        snap.rels.insert(
            id(name),
            StoredRel {
                id: RelId(15 + offset),
                heading,
                kind: RelKind::Base,
                view: None,
                keys: vec![vec![0]],
            },
        );
    }

    fn writes(stmt: Statement) -> Vec<Write> {
        let Statement::Writes(writes) = stmt else {
            panic!("writes");
        };
        writes
    }

    #[test]
    fn assignment_of_union_and_minus_lowers_to_delta_not_insert() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "S", ints(&["sno", "city"]));
        base(&mut snap, "T", ints(&["sno", "city"]));
        let union_query = rel("S").union(rel("S")).finish().expect("union");
        let lowered = lower(&bind_query(&mut snap, &union_query).expect("bind")).expect("lower");
        assert!(matches!(lowered.kind, OpKind::Union(_, _)));

        let assigned = writes(
            builder::assign("S", rel("S").union(rel("S")).finish().expect("union"))
                .expect("assign"),
        );
        let lowered = lower(&bind_writes(&mut snap, &assigned).expect("bind")).expect("lower");
        match lowered.kind {
            OpKind::DeltaUnion { rel, input } => {
                assert_eq!(rel, RelId(15));
                assert!(matches!(input.kind, OpKind::Get { rel: RelId(15) }));
            }
            other => panic!("delta union, got {other:?}"),
        }

        let other = writes(
            builder::assign("S", rel("T").union(rel("S")).finish().expect("union"))
                .expect("assign"),
        );
        let lowered = lower(&bind_writes(&mut snap, &other).expect("bind")).expect("lower");
        match lowered.kind {
            OpKind::Replace { input, .. } => assert!(matches!(input.kind, OpKind::Union(_, _))),
            other => panic!("replace, got {other:?}"),
        }

        let difference = writes(
            builder::assign(
                "S",
                rel("S")
                    .minus(relation(vec![
                        TupleBuilder::new()
                            .field("sno", lit_int(1))
                            .field("city", lit_int(99)),
                    ]))
                    .finish()
                    .expect("minus"),
            )
            .expect("assign"),
        );
        let lowered = lower(&bind_writes(&mut snap, &difference).expect("bind")).expect("lower");
        assert!(matches!(
            lowered.kind,
            OpKind::DeltaMinus { rel: RelId(15), .. }
        ));

        let inserted = writes(
            builder::insert("S", rel("S").union(rel("T")).finish().expect("union"))
                .expect("insert"),
        );
        let lowered = lower(&bind_writes(&mut snap, &inserted).expect("bind")).expect("lower");
        match lowered.kind {
            OpKind::DeltaInsert { input, .. } => {
                assert!(matches!(input.kind, OpKind::Union(_, _)));
            }
            other => panic!("insert, got {other:?}"),
        }
    }

    #[test]
    fn bare_delete_and_update_keep_a_true_predicate() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "S", ints(&["sno", "city"]));
        let deleted = writes(builder::delete("S", None).expect("delete"));
        let lowered = lower(&bind_writes(&mut snap, &deleted).expect("bind")).expect("lower");
        assert!(matches!(
            lowered.kind,
            OpKind::DeltaDelete {
                pred: BoundBool::Lit(true),
                ..
            }
        ));
        let updated = writes(builder::update("S", None, &[("city", lit_int(0))]).expect("update"));
        let lowered = lower(&bind_writes(&mut snap, &updated).expect("bind")).expect("lower");
        assert!(matches!(
            lowered.kind,
            OpKind::DeltaUpdate {
                pred: BoundBool::Lit(true),
                ..
            }
        ));
    }

    #[test]
    fn two_arms_are_one_multiwrite_and_a_repeated_target_is_rejected() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "S", ints(&["sno"]));
        base(&mut snap, "T", ints(&["sno"]));
        let arms = vec![
            Write::Assign {
                target: id("S"),
                expr: rel("S").finish().expect("s"),
            },
            Write::Delete {
                target: id("T"),
                pred: None,
            },
        ];
        let lowered = lower(&bind_writes(&mut snap, &arms).expect("bind")).expect("lower");
        match lowered.kind {
            OpKind::MultiWrite { arms } => {
                assert!(matches!(arms[0].kind, OpKind::Replace { .. }));
                assert!(matches!(arms[1].kind, OpKind::DeltaDelete { .. }));
            }
            other => panic!("multi, got {other:?}"),
        }
        let arm = Bound {
            heading: Heading::empty(),
            keys: None,
            kind: BoundKind::Delete {
                rel: RelId(1),
                pred: BoundBool::Lit(true),
            },
        };
        let dup = Bound {
            heading: Heading::empty(),
            keys: None,
            kind: BoundKind::Writes {
                arms: vec![arm.clone(), arm],
            },
        };
        assert!(matches!(
            lower(&dup).expect_err("dup").kind,
            ErrorKind::Type
        ));
    }
}
