// QueryError is intentionally large; see prax-query/src/lib.rs.
#![allow(clippy::result_large_err)]

//! # prax-mongodb
//!
//! MongoDB driver for the Prax ORM with document mapping and aggregation support.
//!
//! This crate provides:
//! - Connection management with the official MongoDB driver
//! - Built-in connection pooling
//! - Document serialization/deserialization via BSON
//! - Type-safe query building
//! - Aggregation pipeline support
//! - Change streams for real-time updates
//!
//! ## Example
//!
//! ```rust,ignore
//! use prax_mongodb::MongoClient;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Create a client (connection pooling is built-in)
//!     let client = MongoClient::builder()
//!         .uri("mongodb://localhost:27017")
//!         .database("mydb")
//!         .build()
//!         .await?;
//!
//!     // Get a collection
//!     let users = client.collection::<User>("users");
//!
//!     // Insert a document
//!     users.insert_one(User { name: "Alice".into(), age: 30 }).await?;
//!
//!     Ok(())
//! }
//! ```
//!
//! ## Driver versions
//!
//! prax-mongodb is built on the official `mongodb` 3.x driver and `bson` 3.x
//! (TLS through rustls 0.23). Driver and BSON types it exposes (`Bson`,
//! `Document`, `ObjectId`, `mongodb::Collection`, `mongodb::ClientSession`,
//! ...) are those versions'. Compared with prax-mongodb 0.14, which used
//! `mongodb` 2.8 and `bson` 2:
//!
//! - Driver calls take no trailing options argument; options are set on the
//!   returned action (`collection.find(filter).limit(10).await`,
//!   `collection.insert_one(doc).session(&mut session).await`).
//! - [`MongoError::Bson`] wraps `bson::error::Error`, which bson 3 uses for
//!   both directions; the separate `MongoError::BsonDe` variant is gone.
//!   ObjectId parse failures still become [`MongoError::InvalidObjectId`].
//! - [`FilterBuilder::by_id_str`] and [`filter::by_id_str`] return
//!   `bson::error::Error` (was `bson::oid::Error`).
//! - `bson::to_document` / `from_document` are now
//!   `bson::serialize_to_document` / `deserialize_from_document`.
//!
//! ## Document Mapping
//!
//! Models can be mapped to MongoDB documents using serde:
//!
//! ```rust,ignore
//! use serde::{Deserialize, Serialize};
//! use prax_mongodb::ObjectId;
//!
//! #[derive(Debug, Serialize, Deserialize)]
//! struct User {
//!     #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
//!     id: Option<ObjectId>,
//!     name: String,
//!     email: String,
//! }
//! ```

pub(crate) mod capabilities;
pub mod client;
pub mod config;
pub mod document;
pub mod engine;
pub mod error;
pub mod filter;
pub mod row_ref;
pub mod types;
pub mod view;

pub use bson::oid::ObjectId;
pub use bson::{Bson, Document, doc};
pub use client::{MongoClient, MongoClientBuilder};
pub use config::{MongoConfig, MongoConfigBuilder};
pub use engine::MongoEngine;
pub use error::{MongoError, MongoResult};
pub use filter::FilterBuilder;
pub use view::{
    AggregationView, AggregationViewBuilder, MaterializedAggregationView, MergeAction,
    MergeNotMatchedAction, MergeOptions,
};

/// Prelude for convenient imports.
pub mod prelude {
    pub use crate::client::{MongoClient, MongoClientBuilder};
    pub use crate::config::{MongoConfig, MongoConfigBuilder};
    pub use crate::document::DocumentExt;
    pub use crate::engine::MongoEngine;
    pub use crate::error::{MongoError, MongoResult};
    pub use crate::filter::FilterBuilder;
    pub use crate::view::{
        AggregationView, AggregationViewBuilder, MaterializedAggregationView, MergeAction,
        MergeNotMatchedAction, MergeOptions, accumulators, stages,
    };
    pub use bson::oid::ObjectId;
    pub use bson::{Bson, Document, doc};
}
