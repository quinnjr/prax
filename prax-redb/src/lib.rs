// QueryError is intentionally large; see prax-query/src/lib.rs.
#![allow(clippy::result_large_err)]
#![deny(missing_docs)]
#![doc = include_str!("../README.md")]

mod capabilities;
mod catalog;
mod compile;
mod config;
mod engine;
mod error;
mod expr;
mod row_ref;
mod select;
mod statement;
mod store;
mod value;

pub use config::RedbConfig;
pub use engine::RedbEngine;
pub use error::{RedbError, RedbResult};
pub use redb;
pub use row_ref::RedbRowRef;
