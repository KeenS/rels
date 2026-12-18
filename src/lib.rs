//! Embedded relational database. Relations are sets of named tuples.
//!
//! The query language is taught in `docs/tutorial.md` and specified in `docs/reference.md`.
//! A TODO list is `examples/todo.md`.
//!
//! Format version 1 is stable as of 0.2.0. A later change bumps that version, and a logical dump is the migration path.

pub mod ast;
pub mod builder;
pub(crate) mod catalog;
mod csv;
mod dump;
pub mod error;
pub(crate) mod exec;
pub mod limits;
pub(crate) mod logical;
mod observe;
pub(crate) mod parse;
pub(crate) mod physical;
pub(crate) mod storage;
mod txn;
pub mod value;

pub use error::{ConstraintKind, Error, ErrorKind, LimitKind, Result};
pub use observe::{Event, Observer};
pub use storage::wal::SyncMode;
pub use txn::{CancelToken, Cursor, Database, OpenOptions, Outcome, Prepared, Txn};
pub use value::{Attribute, Heading, Ident, RelationValue, Tuple, TypeRef, Value};

/// Crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
