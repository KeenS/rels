//! Pages, the pool, and the crash seam.
//!
//! The database handle is the first non-test caller. Until that pass, only tests reach this module.
#![cfg_attr(not(test), allow(dead_code))]

pub(crate) mod btree;
pub(crate) mod checksum;
pub(crate) mod codec;
pub(crate) mod freelist;
pub(crate) mod hash;
pub(crate) mod page;
pub(crate) mod pager;
pub(crate) mod spill;
pub(crate) mod vfs;
pub(crate) mod wal;
