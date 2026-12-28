//! The schema's conditions in SQL: written for each database
//! ([`SqlBackend::render_condition`](crate::dialect::SqlBackend::render_condition)), and read back from PostgreSQL's catalog
//! ([`parse_catalog`]) to be compared.

mod catalog;
mod render;
#[cfg(test)]
mod tests;

pub use catalog::{normalized, parse_catalog};
