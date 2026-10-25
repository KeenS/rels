//! Execution. The oracle in [`interpret`] is the scalar walk. [`ops`] streams a physical plan.
//!
//! Not a second public API. [`crate::txn::Txn`] owns the cursor.

mod expr;
pub(crate) mod interpret;
mod ops;

pub(crate) use ops::{QueryCursor, open_query};
