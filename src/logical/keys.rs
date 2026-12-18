//! Closed key rules. An operator that is not listed has unknown keys.
//!
//! `None` is unknown. `Some` is the candidate keys that the rule produces, in
//! result ordinals. The empty key (`[[]]`) is the key of a one-tuple result.
//! A join also keeps `(KL ∪ KR) − J` when that set's closure under the two
//! key dependencies is the whole heading. A smaller set is not a key.

use std::collections::{BTreeMap, BTreeSet};

use crate::value::Heading;

use super::{BoundKind, Op, OpKind};

/// Candidate keys of `kind`. `Get` is filled by the caller from the catalog.
pub(crate) fn infer_keys(kind: &BoundKind) -> Option<Vec<Vec<u16>>> {
    match kind {
        BoundKind::Get { .. }
        | BoundKind::Literal { .. }
        | BoundKind::Dum
        | BoundKind::Let { .. }
        | BoundKind::WithRef { .. }
        | BoundKind::Union(_, _)
        | BoundKind::Ungroup { .. }
        | BoundKind::Unwrap { .. }
        | BoundKind::Insert { .. }
        | BoundKind::Delete { .. }
        | BoundKind::Update { .. }
        | BoundKind::Assign { .. }
        | BoundKind::Writes { .. }
        | BoundKind::TClose { .. } => None,
        BoundKind::Times { left, right } => {
            join_keys(&left.keys, &left.heading, &right.keys, &right.heading, &[])
        }
        BoundKind::Dee | BoundKind::Image => Some(vec![vec![]]),
        BoundKind::Project { input, keep } => project_keys(&input.keys, keep),
        BoundKind::Restrict { input, .. }
        | BoundKind::Rename { input }
        | BoundKind::Extend { input, .. }
        | BoundKind::Minus(input, _)
        | BoundKind::Matching { left: input, .. }
        | BoundKind::NotMatching { left: input, .. } => input.keys.clone(),
        BoundKind::Join { left, right, on } => {
            join_keys(&left.keys, &left.heading, &right.keys, &right.heading, on)
        }
        BoundKind::Intersect(left, right) => {
            intersect_keys(&left.keys, &left.heading, &right.keys, &right.heading)
        }
        BoundKind::Summarize { group, .. } => Some(group_key(group.len())),
        BoundKind::Group { input, cols } => {
            let grouped = input.heading.len().saturating_sub(cols.len());
            Some(group_key(grouped))
        }
        BoundKind::Wrap { input, cols } => wrap_keys(&input.keys, &input.heading, cols),
        BoundKind::Top { input, ord, .. } => top_keys(&input.heading, &input.keys, *ord),
    }
}

/// Keys of a lowered plan. `Get` stays `None` here; the caller keeps the declared keys.
pub(crate) fn infer_op(op: &Op) -> Option<Vec<Vec<u16>>> {
    match &op.kind {
        OpKind::Get { .. }
        | OpKind::Literal { .. }
        | OpKind::Dum
        | OpKind::Let { .. }
        | OpKind::WithRef { .. }
        | OpKind::Union(_, _)
        | OpKind::Ungroup { .. }
        | OpKind::Unwrap { .. }
        | OpKind::DeltaInsert { .. }
        | OpKind::DeltaUnion { .. }
        | OpKind::DeltaMinus { .. }
        | OpKind::DeltaDelete { .. }
        | OpKind::DeltaUpdate { .. }
        | OpKind::Replace { .. }
        | OpKind::MultiWrite { .. }
        | OpKind::TClose { .. } => None,
        OpKind::Times { left, right } => {
            join_keys(&left.keys, &left.heading, &right.keys, &right.heading, &[])
        }
        OpKind::Dee => Some(vec![vec![]]),
        OpKind::Project { input, keep } => project_keys(&input.keys, keep),
        OpKind::Restrict { input, .. }
        | OpKind::Rename { input }
        | OpKind::Extend { input, .. }
        | OpKind::Minus(input, _)
        | OpKind::Matching { left: input, .. }
        | OpKind::NotMatching { left: input, .. } => input.keys.clone(),
        OpKind::Join { left, right, on } => {
            join_keys(&left.keys, &left.heading, &right.keys, &right.heading, on)
        }
        OpKind::Intersect(left, right) => {
            intersect_keys(&left.keys, &left.heading, &right.keys, &right.heading)
        }
        OpKind::Summarize { group, .. } => Some(group_key(group.len())),
        OpKind::Group { input, cols } => {
            let grouped = input.heading.len().saturating_sub(cols.len());
            Some(group_key(grouped))
        }
        OpKind::Wrap { input, cols } => wrap_keys(&input.keys, &input.heading, cols),
        OpKind::Top { input, ord, .. } => top_keys(&input.heading, &input.keys, *ord),
    }
}

/// Sort and deduplicate declared keys. Order inside a key is not significant.
pub(crate) fn declared(keys: &[Vec<u16>]) -> Vec<Vec<u16>> {
    canon(keys.iter().cloned())
}

fn project_keys(keys: &Option<Vec<Vec<u16>>>, keep: &[u16]) -> Option<Vec<Vec<u16>>> {
    let keys = keys.as_ref()?;
    let mut out = Vec::new();
    for key in keys {
        let mut mapped = Vec::with_capacity(key.len());
        let mut kept = true;
        for ord in key {
            let Some(pos) = keep.iter().position(|item| item == ord) else {
                kept = false;
                break;
            };
            let Ok(pos) = u16::try_from(pos) else {
                return None;
            };
            mapped.push(pos);
        }
        if kept {
            out.push(mapped);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(canon(out))
    }
}

fn wrap_keys(
    keys: &Option<Vec<Vec<u16>>>,
    heading: &Heading,
    cols: &[u16],
) -> Option<Vec<Vec<u16>>> {
    let keys = keys.as_ref()?;
    let packed: BTreeSet<u16> = cols.iter().copied().collect();
    let survivors: Vec<u16> = heading
        .attrs()
        .iter()
        .map(|attr| attr.ordinal)
        .filter(|ord| !packed.contains(ord))
        .collect();
    let mut out = Vec::new();
    for key in keys {
        if key.iter().any(|ord| packed.contains(ord)) {
            continue;
        }
        let mut mapped = Vec::with_capacity(key.len());
        let mut kept = true;
        for ord in key {
            let Some(pos) = survivors.iter().position(|item| item == ord) else {
                kept = false;
                break;
            };
            let Ok(pos) = u16::try_from(pos) else {
                return None;
            };
            mapped.push(pos);
        }
        if kept {
            out.push(mapped);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(canon(out))
    }
}

fn join_keys(
    left_keys: &Option<Vec<Vec<u16>>>,
    left_heading: &Heading,
    right_keys: &Option<Vec<Vec<u16>>>,
    right_heading: &Heading,
    on: &[(u16, u16)],
) -> Option<Vec<Vec<u16>>> {
    let left_shared: BTreeSet<u16> = on.iter().map(|(ord, _)| *ord).collect();
    let right_shared: BTreeSet<u16> = on.iter().map(|(_, ord)| *ord).collect();
    let mut out = Vec::new();
    if right_keys
        .as_ref()
        .is_some_and(|keys| contains_key(&right_shared, keys))
    {
        out.extend(left_keys.clone()?);
    }
    if left_keys
        .as_ref()
        .is_some_and(|keys| contains_key(&left_shared, keys))
    {
        out.extend(map_right_keys(
            right_keys.as_ref()?,
            right_heading,
            on,
            left_heading.len(),
        )?);
    }
    if let (Some(left_list), Some(right_list)) = (left_keys, right_keys) {
        for left_key in left_list {
            for right_key in right_list {
                let mapped = map_right_keys(
                    std::slice::from_ref(right_key),
                    right_heading,
                    on,
                    left_heading.len(),
                )?;
                let mut reduced: BTreeSet<u16> = left_key
                    .iter()
                    .copied()
                    .chain(mapped[0].iter().copied())
                    .collect();
                for ord in &left_shared {
                    reduced.remove(ord);
                }
                if reduced_key_holds(
                    &reduced,
                    left_list,
                    right_list,
                    left_heading,
                    right_heading,
                    on,
                )? {
                    out.push(reduced.into_iter().collect());
                }
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(canon(out))
    }
}

/// `X` is a superkey when the key dependencies and the join equalities close it
/// over both headings. `{pno}` fails that test; `{city, pno}` passes it.
fn reduced_key_holds(
    seed: &BTreeSet<u16>,
    left_keys: &[Vec<u16>],
    right_keys: &[Vec<u16>],
    left: &Heading,
    right: &Heading,
    on: &[(u16, u16)],
) -> Option<bool> {
    let shared: BTreeMap<u16, u16> = on
        .iter()
        .copied()
        .map(|(left_ord, right_ord)| (right_ord, left_ord))
        .collect();
    let mut right_at = BTreeMap::new();
    let mut next = left.len();
    for attr in right.attrs() {
        if shared.contains_key(&attr.ordinal) {
            continue;
        }
        right_at.insert(u16::try_from(next).ok()?, attr.ordinal);
        next += 1;
    }
    let mut left_have = BTreeSet::new();
    let mut right_have = BTreeSet::new();
    for ord in seed {
        if usize::from(*ord) < left.len() {
            left_have.insert(*ord);
        } else {
            right_have.insert(*right_at.get(ord)?);
        }
    }
    loop {
        let before = left_have.len() + right_have.len();
        for &(left_ord, right_ord) in on {
            if left_have.contains(&left_ord) {
                right_have.insert(right_ord);
            }
            if right_have.contains(&right_ord) {
                left_have.insert(left_ord);
            }
        }
        if left_keys
            .iter()
            .any(|key| key.iter().all(|ord| left_have.contains(ord)))
        {
            for attr in left.attrs() {
                left_have.insert(attr.ordinal);
            }
        }
        if right_keys
            .iter()
            .any(|key| key.iter().all(|ord| right_have.contains(ord)))
        {
            for attr in right.attrs() {
                right_have.insert(attr.ordinal);
            }
        }
        if left_have.len() + right_have.len() == before {
            break;
        }
    }
    Some(
        left.attrs()
            .iter()
            .all(|attr| left_have.contains(&attr.ordinal))
            && right
                .attrs()
                .iter()
                .all(|attr| right_have.contains(&attr.ordinal)),
    )
}

fn intersect_keys(
    left_keys: &Option<Vec<Vec<u16>>>,
    left_heading: &Heading,
    right_keys: &Option<Vec<Vec<u16>>>,
    right_heading: &Heading,
) -> Option<Vec<Vec<u16>>> {
    match (left_keys, right_keys) {
        (None, None) => None,
        (Some(keys), None) => non_empty(keys.clone()),
        (None, Some(keys)) => non_empty(align_keys(keys, right_heading, left_heading)?),
        (Some(left_keys), Some(right_keys)) => {
            let mut out = left_keys.clone();
            out.extend(align_keys(right_keys, right_heading, left_heading)?);
            Some(canon(out))
        }
    }
}

fn non_empty(keys: Vec<Vec<u16>>) -> Option<Vec<Vec<u16>>> {
    if keys.is_empty() {
        None
    } else {
        Some(canon(keys))
    }
}

fn top_keys(
    heading: &Heading,
    keys: &Option<Vec<Vec<u16>>>,
    ord: Option<u16>,
) -> Option<Vec<Vec<u16>>> {
    let mut out = match keys {
        Some(keys) if !keys.is_empty() => keys.clone(),
        _ => vec![heading.attrs().iter().map(|attr| attr.ordinal).collect()],
    };
    if let Some(ord) = ord {
        out.push(vec![ord]);
    }
    Some(canon(out))
}

fn group_key(width: usize) -> Vec<Vec<u16>> {
    if width == 0 {
        return vec![vec![]];
    }
    let mut key = Vec::with_capacity(width);
    for ord in 0..width {
        let Ok(ord) = u16::try_from(ord) else {
            return Vec::new();
        };
        key.push(ord);
    }
    vec![key]
}

fn contains_key(shared: &BTreeSet<u16>, keys: &[Vec<u16>]) -> bool {
    keys.iter()
        .any(|key| key.iter().all(|ord| shared.contains(ord)))
}

fn map_right_keys(
    keys: &[Vec<u16>],
    right: &Heading,
    on: &[(u16, u16)],
    left_len: usize,
) -> Option<Vec<Vec<u16>>> {
    let shared: BTreeMap<u16, u16> = on.iter().map(|(left, right)| (*right, *left)).collect();
    let mut right_only = BTreeMap::new();
    let mut next = left_len;
    for attr in right.attrs() {
        if shared.contains_key(&attr.ordinal) {
            continue;
        }
        right_only.insert(attr.ordinal, u16::try_from(next).ok()?);
        next += 1;
    }
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let mut mapped = Vec::with_capacity(key.len());
        for ord in key {
            if let Some(left) = shared.get(ord) {
                mapped.push(*left);
            } else {
                mapped.push(*right_only.get(ord)?);
            }
        }
        out.push(mapped);
    }
    Some(out)
}

fn align_keys(keys: &[Vec<u16>], from: &Heading, to: &Heading) -> Option<Vec<Vec<u16>>> {
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let mut mapped = Vec::with_capacity(key.len());
        for ord in key {
            let name = from
                .attrs()
                .iter()
                .find(|attr| attr.ordinal == *ord)
                .map(|attr| &attr.name)?;
            mapped.push(to.get(name)?.ordinal);
        }
        out.push(mapped);
    }
    Some(out)
}

fn canon(keys: impl IntoIterator<Item = Vec<u16>>) -> Vec<Vec<u16>> {
    let mut out: Vec<Vec<u16>> = keys
        .into_iter()
        .map(|mut key| {
            key.sort_unstable();
            key.dedup();
            key
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::super::bind::bind_query;
    use super::super::{Bound, CatalogSnapshot, RelId, RelKind, StoredRel};
    use crate::ast::{AggFunc, AggItem};
    use crate::builder::{TupleBuilder, dee, dum, lit_int, rel, relation};
    use crate::value::{Heading, Ident, TypeRef};

    fn id(name: &str) -> Ident {
        Ident::new(name).expect(name)
    }

    fn int_ty() -> TypeRef {
        TypeRef::named(Ident::builtin("Int"))
    }

    fn ints(names: &[&str]) -> Heading {
        Heading::try_new(names.iter().map(|name| (id(name), int_ty())).collect()).expect("heading")
    }

    fn base(snap: &mut CatalogSnapshot, name: &str, heading: Heading, keys: &[&[u16]]) {
        let offset = u32::try_from(snap.rels.len()).expect("rel id");
        snap.rels.insert(
            id(name),
            StoredRel {
                id: RelId(15 + offset),
                heading,
                kind: RelKind::Base,
                view: None,
                keys: keys.iter().map(|key| key.to_vec()).collect(),
            },
        );
    }

    fn bound(snap: &mut CatalogSnapshot, query: crate::builder::RelBuilder) -> Bound {
        bind_query(&mut *snap, &query.finish().expect("query")).expect("bind")
    }

    fn names(bound: &Bound) -> Vec<&str> {
        bound
            .heading
            .attrs()
            .iter()
            .map(|attr| attr.name.as_str())
            .collect()
    }

    fn needs_distinct(keys: &Option<Vec<Vec<u16>>>) -> bool {
        keys.as_ref().is_none_or(|keys| keys.is_empty())
    }

    #[test]
    fn a_key_preserving_project_does_not_need_distinct() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a", "b", "c"]), &[&[0], &[1, 2]]);
        let kept = bound(&mut snap, rel("R").project(["c", "a"]));
        assert_eq!(names(&kept), ["c", "a"]);
        assert_eq!(kept.keys, Some(vec![vec![1]]));
        assert!(!needs_distinct(&kept.keys));
        let both = bound(&mut snap, rel("R").project(["b", "c"]));
        assert_eq!(both.keys, Some(vec![vec![0, 1]]));
        assert!(!needs_distinct(&both.keys));
    }

    #[test]
    fn a_project_that_drops_every_key_needs_distinct() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "R", ints(&["a", "b", "c"]), &[&[0], &[1, 2]]);
        let dropped = bound(&mut snap, rel("R").project(["b"]));
        assert_eq!(names(&dropped), ["b"]);
        assert!(dropped.keys.is_none());
        assert!(needs_distinct(&dropped.keys));
        let but = bound(&mut snap, rel("R").all_but(["a"]));
        assert_eq!(names(&but), ["b", "c"]);
        assert_eq!(but.keys, Some(vec![vec![0, 1]]));
    }

    #[test]
    fn join_does_not_invent_a_key_from_the_union_minus_the_join() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "S", ints(&["sno", "city"]), &[&[0]]);
        base(&mut snap, "SP", ints(&["sno", "pno", "qty"]), &[&[0, 1]]);
        let joined = bound(&mut snap, rel("S").join(rel("SP")));
        assert_eq!(names(&joined), ["sno", "city", "pno", "qty"]);
        // Shared `sno` contains S's key, so SP's key survives as {sno, pno}.
        // `{pno}` is `(KL ∪ KR) − J` and its closure is not the heading.
        assert_eq!(joined.keys, Some(vec![vec![0, 2]]));
        let only_pno = bound(&mut snap, rel("S").join(rel("SP")).project(["pno"]));
        assert!(only_pno.keys.is_none());
        assert!(needs_distinct(&only_pno.keys));

        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "S", ints(&["sno", "city"]), &[&[1]]);
        base(&mut snap, "SP", ints(&["sno", "pno", "qty"]), &[&[1]]);
        let kept = bound(&mut snap, rel("S").join(rel("SP")));
        assert_eq!(names(&kept), ["sno", "city", "pno", "qty"]);
        assert_eq!(kept.keys, Some(vec![vec![1, 2]]));
        let projected = bound(&mut snap, rel("S").join(rel("SP")).project(["city", "pno"]));
        assert_eq!(projected.keys, Some(vec![vec![0, 1]]));
        assert!(!needs_distinct(&projected.keys));
    }

    #[test]
    fn projection_list_order_is_the_ordinal_order() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "SP", ints(&["sno", "pno", "qty"]), &[&[0, 1]]);
        let projected = bound(&mut snap, rel("SP").project(["sno", "qty", "pno"]));
        assert_eq!(names(&projected), ["sno", "qty", "pno"]);
        assert_eq!(
            projected
                .heading
                .attrs()
                .iter()
                .map(|attr| attr.ordinal)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        let literal = bound(
            &mut snap,
            relation(vec![
                TupleBuilder::new()
                    .field("qty", lit_int(1))
                    .field("sno", lit_int(2)),
            ]),
        );
        assert_eq!(names(&literal), ["qty", "sno"]);
        assert!(literal.keys.is_none());
    }

    #[test]
    fn the_closed_rules_cover_the_remaining_operators() {
        let mut snap = CatalogSnapshot::new();
        base(&mut snap, "S", ints(&["sno", "city"]), &[&[0]]);
        base(&mut snap, "T", ints(&["sno", "status"]), &[&[0], &[1]]);
        base(&mut snap, "U", ints(&["city", "sno"]), &[&[1]]);
        base(&mut snap, "P", ints(&["pno"]), &[&[0]]);

        let restricted = bound(
            &mut snap,
            rel("S").restrict(crate::ast::BoolExpr::Lit(true)),
        );
        assert_eq!(restricted.keys, Some(vec![vec![0]]));

        let renamed = bound(&mut snap, rel("S").rename("sno", "supplier"));
        assert_eq!(names(&renamed), ["supplier", "city"]);
        assert_eq!(renamed.keys, Some(vec![vec![0]]));

        let extended = bound(&mut snap, rel("S").extend("n", lit_int(1)));
        assert_eq!(names(&extended), ["sno", "city", "n"]);
        assert_eq!(extended.keys, Some(vec![vec![0]]));

        let difference = bound(&mut snap, rel("S").minus(rel("S")));
        assert_eq!(difference.keys, Some(vec![vec![0]]));
        let unioned = bound(&mut snap, rel("S").union(rel("S")));
        assert!(unioned.keys.is_none());

        let matched = bound(&mut snap, rel("S").matching(rel("T")));
        assert_eq!(matched.keys, Some(vec![vec![0]]));
        let excluded = bound(&mut snap, rel("T").not_matching(rel("S")));
        assert_eq!(excluded.keys, Some(vec![vec![0], vec![1]]));

        let both = bound(&mut snap, rel("S").join(rel("T")));
        assert_eq!(names(&both), ["sno", "city", "status"]);
        assert_eq!(both.keys, Some(vec![vec![0], vec![2]]));

        let common = bound(&mut snap, rel("S").intersect(rel("U")));
        assert_eq!(names(&common), ["sno", "city"]);
        assert_eq!(common.keys, Some(vec![vec![0]]));

        let product = bound(&mut snap, rel("S").times(rel("P")));
        assert_eq!(names(&product), ["sno", "city", "pno"]);
        assert_eq!(product.keys, Some(vec![vec![0, 2]]));
        let with_dee = bound(&mut snap, rel("S").join(dee()));
        assert_eq!(names(&with_dee), ["sno", "city"]);
        assert_eq!(with_dee.keys, Some(vec![vec![0]]));

        let counted = AggItem {
            name: id("n"),
            func: AggFunc::Count,
            arg: None,
        };
        let summary = bound(
            &mut snap,
            rel("S").summarize(&["city"], vec![counted.clone()]),
        );
        assert_eq!(names(&summary), ["city", "n"]);
        assert_eq!(summary.keys, Some(vec![vec![0]]));
        let grand = bound(&mut snap, rel("S").summarize(&[], vec![counted]));
        assert_eq!(grand.keys, Some(vec![vec![]]));

        let grouped = bound(&mut snap, rel("S").group(&["city"], "g"));
        assert_eq!(names(&grouped), ["sno", "g"]);
        assert_eq!(grouped.keys, Some(vec![vec![0]]));
        let whole = bound(&mut snap, rel("S").group(&["sno", "city"], "g"));
        assert_eq!(names(&whole), ["g"]);
        assert_eq!(whole.keys, Some(vec![vec![]]));

        let wrapped = bound(&mut snap, rel("S").wrap(&["city"], "w"));
        assert_eq!(names(&wrapped), ["sno", "w"]);
        assert_eq!(wrapped.keys, Some(vec![vec![0]]));
        let lost = bound(&mut snap, rel("S").wrap(&["sno"], "w"));
        assert!(lost.keys.is_none());

        let dee = bound(&mut snap, dee());
        assert_eq!(dee.keys, Some(vec![vec![]]));
        let dum = bound(&mut snap, dum());
        assert!(dum.keys.is_none());
        let with = bound(&mut snap, rel("S").with("t", rel("t")));
        assert!(with.keys.is_none());

        let mut nested = CatalogSnapshot::new();
        let parts = TypeRef::Relation(ints(&["pno", "qty"]));
        base(
            &mut nested,
            "G",
            Heading::try_new(vec![(id("sno"), int_ty()), (id("parts"), parts)]).expect("heading"),
            &[&[0]],
        );
        let flat = bound(&mut nested, rel("G").ungroup("parts"));
        assert_eq!(names(&flat), ["sno", "pno", "qty"]);
        assert!(flat.keys.is_none());
    }
}
