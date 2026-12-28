//! The schema's conditions in SQL: written for each database
//! ([`SqlBackend::render_condition`](crate::dialect::SqlBackend::render_condition)), and read back from PostgreSQL's catalog
//! ([`parse_catalog`]) to be compared.

mod casts;
mod catalog;
mod render;
#[cfg(test)]
mod tests;

pub(crate) use casts::{Type, with_casts};
pub use catalog::{normalized, parse_catalog};
pub(crate) use render::is_condition;
