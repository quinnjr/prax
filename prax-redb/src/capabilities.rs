//! Capabilities of the redb engine.
//!
//! Relation filters, correlated and scalar subqueries, and nested writes are
//! executed by this crate. JSON paths, generated columns, full-text search,
//! array operators and row locks are not supported.

use prax_query::capabilities::{
    SupportsCorrelatedSubquery, SupportsNestedWrites, SupportsRelationFilter,
    SupportsScalarSubqueryInSelect,
};

use crate::engine::RedbEngine;

impl SupportsRelationFilter for RedbEngine {}
impl SupportsCorrelatedSubquery for RedbEngine {}
impl SupportsScalarSubqueryInSelect for RedbEngine {}
impl SupportsNestedWrites for RedbEngine {}
