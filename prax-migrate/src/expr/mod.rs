//! The schema's conditions in SQL: written for each database
//! ([`SqlBackend::render_condition`](crate::dialect::SqlBackend::render_condition)), and read back from PostgreSQL's catalog
//! ([`parse_catalog`]) to be compared.

mod catalog;
mod render;
#[cfg(test)]
mod tests;

pub use catalog::{normalized, parse_catalog};
pub(crate) use render::is_condition;

/// Whether two conditions, as PostgreSQL prints them or as a schema has
/// them in a string, are the same one. `false` when either is not read.
#[must_use]
pub fn same_condition(left: &str, right: &str) -> bool {
    match (parse_catalog(left), parse_catalog(right)) {
        (Some(left), Some(right)) => normalized(&left) == normalized(&right),
        _ => false,
    }
}
