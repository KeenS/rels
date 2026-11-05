//! System catalog. Relations are real base relations; page 0 only stores their roots.
//!
//! Create calls `bootstrap`. Headings stay here so later passes return the same ones.
#![cfg_attr(not(test), allow(dead_code))]

mod bootstrap;
mod ddl;
mod layout;
mod mutate;

#[cfg_attr(not(test), allow(unused_imports))]
pub(crate) use bootstrap::catalog_replace_row;
pub(crate) use bootstrap::{bootstrap, catalog_rows};
pub(crate) use ddl::execute_statement;
pub(crate) use ddl::load_snapshot;
#[cfg_attr(not(test), allow(unused_imports))]
pub(crate) use ddl::load_type_env;
pub(crate) use layout::{layout_of, spell_type};
pub(crate) use mutate::{
    IndexSpec, create_base, delete_key, distinct_mismatch, get_key, insert_tuple, probe_index,
    replace_relation, scan_rel, update_tuple,
};
