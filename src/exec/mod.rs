//! Execution. The oracle in [`interpret`] is the scalar walk. [`ops`] streams a physical plan.
//!
//! Not a second public API. [`crate::txn::Txn`] owns the cursor.

mod expr;
mod hashspill;
mod image;
pub(crate) mod interpret;
mod ops;

#[cfg(test)]
pub(crate) use ops::open_query_sorted;
pub(crate) use ops::{
    QueryCursor, QueryLimits, check_database, check_params, enforce_constraints,
    execute_planned_write, execute_write, explain_statement, open_planned, open_query, plan_query,
    plan_write,
};
