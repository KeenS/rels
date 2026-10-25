//! System catalog. Relations are real base relations; page 0 only stores their roots.
//!
//! Create calls `bootstrap`. Headings stay here so later passes return the same ones.
#![cfg_attr(not(test), allow(dead_code))]

mod bootstrap;

pub(crate) use bootstrap::bootstrap;
