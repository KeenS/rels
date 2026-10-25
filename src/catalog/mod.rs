//! System catalog. Relations are real base relations; page 0 only stores their roots.
//!
//! The database handle is the first non-test caller. Until that pass, only tests reach this module.
#![cfg_attr(not(test), allow(dead_code))]

mod bootstrap;
