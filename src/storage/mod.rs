//! Pages and the crash seam. Not a database yet.
//!
//! The pager is the first non-test caller. Until that pass, only tests reach this module.
#![cfg_attr(not(test), allow(dead_code))]

pub(crate) mod checksum;
pub(crate) mod page;
pub(crate) mod vfs;
