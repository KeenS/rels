//! Rule costs. These choose a join method. They are not a claim about quality.
//!
//! ```text
//! cost_index_lookup = height(index) + overflow
//! cost_scan         = cardinality
//! cost_inl          = outer_card * (height(inner) + 1)
//! cost_hash_join    = outer_card + inner_card
//! cost_merge_join   = outer_card + inner_card
//! ```

#![cfg_attr(not(test), allow(dead_code))]

/// Pages read for one unique-key lookup.
pub(super) fn index_lookup(height: u32, overflow: u64) -> u64 {
    u64::from(height).saturating_add(overflow)
}

/// Pages read for a scan. v1 uses the cardinality as the cost.
pub(super) fn scan(cardinality: u64) -> u64 {
    cardinality
}

/// Index nested loop. `height` is the inner index.
pub(super) fn index_nested_loop(outer_card: u64, height: u32) -> u64 {
    outer_card.saturating_mul(u64::from(height).saturating_add(1))
}

/// Hash join. The arguments are the two inputs; the sum does not depend on which is built.
pub(super) fn hash_join(outer_card: u64, inner_card: u64) -> u64 {
    outer_card.saturating_add(inner_card)
}

/// Merge join. Available only when both inputs are already ordered on the key.
pub(super) fn merge_join(outer_card: u64, inner_card: u64) -> u64 {
    hash_join(outer_card, inner_card)
}

/// Restrict estimate. A contradiction is 0. A full unique-key equality is 1.
/// Anything else is `max(1, card / 10)` when the input is not empty.
pub(super) fn restrict(card: u64, unique_hit: bool, contradiction: bool) -> u64 {
    if card == 0 || contradiction {
        0
    } else if unique_hit {
        1
    } else {
        (card / 10).max(1)
    }
}

/// Equijoin estimate. A key contained in the join attributes contributes the other side.
/// Neither key: `max(left, right)`. An empty input is empty.
pub(super) fn join(left: u64, right: u64, left_key: bool, right_key: bool) -> u64 {
    if left == 0 || right == 0 {
        return 0;
    }
    match (left_key, right_key) {
        (true, true) => left.min(right),
        (true, false) => right,
        (false, true) => left,
        (false, false) => left.max(right),
    }
}

/// `TIMES`, and a natural join whose shared attributes are empty.
pub(super) fn product(left: u64, right: u64) -> u64 {
    left.saturating_mul(right)
}

/// Distinct project whose key did not survive.
pub(super) fn distinct(card: u64) -> u64 {
    card / 2
}

#[cfg(test)]
mod tests {
    use super::{
        distinct, hash_join, index_lookup, index_nested_loop, join, merge_join, product, restrict,
        scan,
    };

    #[test]
    fn formulas_match_the_design() {
        assert_eq!(index_lookup(3, 2), 5);
        assert_eq!(scan(10), 10);
        assert_eq!(index_nested_loop(4, 2), 12);
        assert_eq!(hash_join(3, 5), 8);
        assert_eq!(merge_join(3, 5), hash_join(3, 5));
        assert_eq!(restrict(100, false, false), 10);
        assert_eq!(restrict(100, true, false), 1);
        assert_eq!(restrict(100, false, true), 0);
        assert_eq!(restrict(0, true, false), 0);
        assert_eq!(restrict(5, false, false), 1);
        assert_eq!(join(10, 4, true, false), 4);
        assert_eq!(join(10, 4, false, true), 10);
        assert_eq!(join(10, 4, true, true), 4);
        assert_eq!(join(10, 4, false, false), 10);
        assert_eq!(join(0, 4, false, false), 0);
        assert_eq!(product(3, 4), 12);
        assert_eq!(distinct(100), 50);
    }
}
