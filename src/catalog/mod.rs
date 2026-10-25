//! System catalog. Relations are real base relations; page 0 only stores their roots.
//!
//! Create calls `bootstrap`. Headings stay here so later passes return the same ones.
#![cfg_attr(not(test), allow(dead_code))]

mod bootstrap;
mod mutate;

pub(crate) use bootstrap::bootstrap;
pub(crate) use mutate::{
    IndexSpec, create_base, delete_key, get_key, insert_tuple, probe_index, scan_rel, update_tuple,
};
