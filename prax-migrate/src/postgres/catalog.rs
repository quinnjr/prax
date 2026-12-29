//! What a PostgreSQL database consists of, as text: the snapshot of a
//! baseline migration, and the check of a database against it before the
//! database is adopted.
//!
//! A snapshot is the file [`CATALOG_FILE`] in the baseline's directory, one
//! line for each object: its kind, its name and its definition as PostgreSQL
//! writes it, with every name qualified. It covers every schema but the
//! system's: tables with their columns, constraints, indexes, triggers,
//! rules, policies and statistics, views, sequences, types, functions,
//! extensions and comments.
//!
//! It does not cover the data, the order of a table's columns, owners,
//! grants, the versions of extensions, or prax's own comments on views.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use prax_postgres::{PgEngine, PgPoolBuilder};
use prax_query::filter::FilterValue;
use prax_query::row::{FromRow, RowError, RowRef};
use prax_query::traits::{Model, QueryEngine};

use crate::adopt::AdoptionConfig;
use crate::error::{MigrateResult, MigrationError};
use crate::file::MigrationFile;
use crate::shadow::{ShadowConfig, ShadowDatabase};
use crate::step::{LegacyObject, MigrationStep};

use super::adopt::AdoptionVerifier;
use super::executor::in_transaction;
use super::store::quote_ident;

/// The name of a baseline's snapshot, in its directory.
pub const CATALOG_FILE: &str = "catalog.txt";

/// First line of a snapshot, before the server's version.
const HEADER: &str = "# prax catalog snapshot, PostgreSQL ";

/// Session settings PostgreSQL writes definitions by. With only the system's
/// schema on the path, it qualifies every name.
const SETTINGS: [(&str, &str); 6] = [
    ("search_path", "pg_catalog"),
    ("TimeZone", "UTC"),
    ("DateStyle", "ISO, MDY"),
    ("IntervalStyle", "postgres"),
    ("extra_float_digits", "1"),
    ("quote_all_identifiers", "off"),
];

/// Every object: `kind`, `schema`, `name`, `definition`, the `relation` it
/// is part of (its own name for a table), and its `oid`.
const OBJECTS: &str = include_str!("catalog.sql");

/// An object of a database.
struct Object {
    kind: String,
    schema: Option<String>,
    name: String,
    definition: String,
    relation: Option<String>,
    oid: i64,
}

impl Model for Object {
    const MODEL_NAME: &'static str = "CatalogObject";
    const TABLE_NAME: &'static str = "catalog";
    const PRIMARY_KEY: &'static [&'static str] = &["kind", "name"];
    const COLUMNS: &'static [&'static str] =
        &["kind", "schema", "name", "definition", "relation", "oid"];
}

impl FromRow for Object {
    fn from_row(row: &impl RowRef) -> Result<Self, RowError> {
        Ok(Self {
            kind: row.get_string("kind")?,
            schema: row.get_string_opt("schema")?,
            name: row.get_string("name")?,
            definition: row.get_string("definition")?,
            relation: row.get_string_opt("relation")?,
            oid: row.get_i64("oid")?,
        })
    }
}

/// A line of text, or one number, of a query.
struct TextRow(Option<String>);

impl Model for TextRow {
    const MODEL_NAME: &'static str = "CatalogText";
    const TABLE_NAME: &'static str = "catalog";
    const PRIMARY_KEY: &'static [&'static str] = &["text"];
    const COLUMNS: &'static [&'static str] = &["text"];
}

impl FromRow for TextRow {
    fn from_row(row: &impl RowRef) -> Result<Self, RowError> {
        Ok(Self(row.get_string_opt("text")?))
    }
}

/// The `text` column of the only row of `sql`.
async fn text(
    engine: &PgEngine,
    sql: &str,
    params: Vec<FilterValue>,
) -> MigrateResult<Option<String>> {
    let row: TextRow = engine
        .query_one(sql, params)
        .await
        .map_err(MigrationError::from)?;
    Ok(row.0)
}

/// Set the session settings of `values` until the transaction ends.
async fn set(engine: &PgEngine, values: &[(&str, String)]) -> MigrateResult<()> {
    let calls: Vec<String> = values
        .iter()
        .map(|(name, value)| {
            format!(
                "pg_catalog.set_config('{name}', '{}', true)",
                value.replace('\'', "''")
            )
        })
        .collect();
    engine
        .batch_execute(&format!("SELECT {};", calls.join(", ")))
        .await
        .map_err(MigrationError::from)
}

/// The version of the server and its objects. In a transaction, whose
/// settings are the same after.
async fn read(engine: &PgEngine) -> MigrateResult<(String, Vec<Object>)> {
    let mut before = Vec::new();
    for (name, _) in SETTINGS {
        let sql = format!("SELECT pg_catalog.current_setting('{name}') AS text");
        before.push((
            name,
            text(engine, &sql, Vec::new()).await?.unwrap_or_default(),
        ));
    }
    set(engine, &SETTINGS.map(|(n, v)| (n, v.to_string()))).await?;
    let version = "SELECT current_setting('server_version') AS text";
    let version = text(engine, version, Vec::new()).await?.unwrap_or_default();
    let objects = engine
        .query_many(OBJECTS, Vec::new())
        .await
        .map_err(MigrationError::from)?;
    set(engine, &before).await?;
    Ok((version, objects))
}

/// The objects of a database: each one's definition by its kind and name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    version: String,
    objects: BTreeMap<(String, String), Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    schema: Option<String>,
    definition: String,
}

impl Catalog {
    fn new(version: String, objects: impl IntoIterator<Item = Object>) -> Self {
        let objects = objects.into_iter().map(|o| {
            let entry = Entry {
                schema: o.schema,
                definition: o.definition,
            };
            ((o.kind, o.name), entry)
        });
        Self {
            version,
            objects: objects.collect(),
        }
    }

    /// The catalog of the database `engine` is connected to.
    pub async fn of_database(engine: &PgEngine) -> MigrateResult<Self> {
        let (version, objects) = if engine.in_transaction() {
            read(engine).await?
        } else {
            in_transaction(engine, |tx| async move { read(&tx).await }).await?
        };
        Ok(Self::new(version, objects))
    }

    /// The catalog of what `baseline` builds, in a temporary database made
    /// as `config` says and dropped after. `schema` is created first when it
    /// is not there. The baseline's Rust steps, which fill in data, do not
    /// run.
    pub async fn of_baseline(
        baseline: &MigrationFile,
        config: ShadowConfig,
        schema: Option<&str>,
    ) -> MigrateResult<Self> {
        let mut baseline = baseline.clone();
        baseline
            .steps
            .retain(|step| !matches!(step, MigrationStep::Rust { .. }));
        let mut shadow = ShadowDatabase::new(config);
        shadow.create().await?;
        let catalog = Self::built(&mut shadow, &baseline, schema).await;
        let dropped = shadow.drop().await;
        let catalog = catalog?;
        dropped?;
        Ok(catalog)
    }

    async fn built(
        shadow: &mut ShadowDatabase,
        baseline: &MigrationFile,
        schema: Option<&str>,
    ) -> MigrateResult<Self> {
        let pool = PgPoolBuilder::new()
            .url(shadow.url())
            .max_connections(1)
            .build()
            .await
            .map_err(|e| MigrationError::Database(format!("connect: {e}")))?;
        let engine = PgEngine::new(pool);
        if let Some(schema) = schema {
            let create = format!("CREATE SCHEMA IF NOT EXISTS {}", quote_ident(schema));
            engine
                .batch_execute(&create)
                .await
                .map_err(MigrationError::from)?;
        }
        shadow.apply_migration(baseline).await?;
        Self::of_database(&engine).await
    }

    /// How `actual` differs from this one, a line for each object, in the
    /// schemas this one has something in. An extension only `actual` has is
    /// no difference.
    #[must_use]
    pub fn differences(&self, actual: &Self) -> Vec<String> {
        self.differences_with(actual, None)
    }

    /// [`Self::differences`], in `schema` too.
    fn differences_with(&self, actual: &Self, schema: Option<&str>) -> Vec<String> {
        let filled = self.objects.iter().filter(|(key, _)| key.0 != "schema");
        let mut known: BTreeSet<&str> = filled.filter_map(|(_, e)| e.schema.as_deref()).collect();
        known.extend(schema);
        let missing = self
            .objects
            .iter()
            .filter(|(key, entry)| {
                !actual.objects.contains_key(*key) && !self.is_index_in_both(actual, key, entry)
            })
            .map(|((kind, name), _)| format!("{kind} {name} is missing"));
        let changed = self.objects.iter().filter_map(|(key, expected)| {
            let found = actual.objects.get(key)?;
            (found.definition != expected.definition).then(|| {
                format!(
                    "{} {} is `{}`, not `{}`",
                    key.0,
                    key.1,
                    shown(&found.definition),
                    shown(&expected.definition)
                )
            })
        });
        let extra = actual
            .objects
            .iter()
            .filter(|(key, entry)| {
                !self.objects.contains_key(*key)
                    && !self.is_index_in_both(actual, key, entry)
                    && key.0 != "extension"
                    && key.0 != "schema"
                    && entry.schema.as_deref().is_some_and(|s| known.contains(s))
            })
            .map(|((kind, name), _)| format!("{kind} {name} is not in the baseline"));
        missing.chain(changed).chain(extra).collect()
    }

    /// Whether `entry` is a unique constraint that only adds a name to an
    /// index both have. A schema does not tell the two apart.
    fn is_index_in_both(&self, other: &Self, key: &(String, String), entry: &Entry) -> bool {
        let (kind, constraint) = key;
        if kind != "constraint"
            || !entry.definition.starts_with("UNIQUE ")
            || entry.definition.contains(" DEFERRABLE")
        {
            return false;
        }
        let Some(schema) = &entry.schema else {
            return false;
        };
        self.objects.iter().any(|(key, index)| {
            let table = key
                .1
                .strip_prefix(schema.as_str())
                .and_then(|own| constraint.strip_suffix(own));
            key.0 == "index"
                && other.objects.get(key) == Some(index)
                && table.is_some_and(|t| index.definition.contains(&format!(" ON {t} USING ")))
        })
    }

    /// The major version of the server it was read from.
    fn major(&self) -> &str {
        self.version.split('.').next().unwrap_or_default()
    }
}

/// `definition` on one line.
fn shown(definition: &str) -> String {
    definition.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` without the characters that end a field or a line.
fn escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

impl fmt::Display for Catalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{HEADER}{}", self.version)?;
        writeln!(
            f,
            "# Written by `prax migrate snapshot`: kind, schema, name and definition."
        )?;
        for ((kind, name), entry) in &self.objects {
            let schema = entry.schema.as_deref().unwrap_or_default();
            let fields = [kind, schema, name, &entry.definition].map(escape);
            writeln!(f, "{}", fields.join("\t"))?;
        }
        Ok(())
    }
}

impl FromStr for Catalog {
    type Err = MigrationError;

    fn from_str(text: &str) -> MigrateResult<Self> {
        let invalid = |message: String| MigrationError::InvalidMigration(message);
        let mut lines = text.lines();
        let version = lines
            .next()
            .and_then(|line| line.strip_prefix(HEADER))
            .ok_or_else(|| invalid("not a prax catalog snapshot".to_string()))?;
        let mut objects = BTreeMap::new();
        for (n, line) in lines.enumerate().filter(|(_, l)| !l.starts_with('#')) {
            let fields: Vec<String> = line.split('\t').map(unescape).collect();
            let Ok([kind, schema, name, definition]) = <[String; 4]>::try_from(fields) else {
                return Err(invalid(format!("line {} is not an object", n + 2)));
            };
            let entry = Entry {
                schema: Some(schema).filter(|s| !s.is_empty()),
                definition,
            };
            objects.insert((kind, name), entry);
        }
        if objects.is_empty() {
            return Err(invalid("the snapshot is empty".to_string()));
        }
        Ok(Self {
            version: version.to_string(),
            objects,
        })
    }
}

/// The database must be what the baseline builds: its catalog is compared
/// with the baseline's snapshot ([`CATALOG_FILE`]). The tracking tables and
/// the configured legacy objects are left out.
pub struct CatalogVerifier;

#[async_trait]
impl AdoptionVerifier for CatalogVerifier {
    async fn verify(
        &self,
        engine: &PgEngine,
        config: &AdoptionConfig,
        baseline: &MigrationFile,
    ) -> MigrateResult<Vec<String>> {
        let path = baseline.path.join(CATALOG_FILE);
        let expected: Catalog = match tokio::fs::read_to_string(&path).await {
            Ok(text) => match text.parse() {
                Ok(catalog) => catalog,
                Err(e) => {
                    return Ok(vec![format!("{}: {e}", path.display())]);
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(vec![format!(
                    "the baseline has no {CATALOG_FILE} to compare the database with: write it \
                     with `prax migrate snapshot`, or turn the comparison off with \
                     `verify_catalog = false`"
                )]);
            }
            Err(e) => {
                return Ok(vec![format!("cannot read {}: {e}", path.display())]);
            }
        };

        let schema = "SELECT quote_ident(current_schema()) AS text";
        let schema = text(engine, schema, Vec::new()).await?.unwrap_or_default();
        let mut tracking = Vec::new();
        for table in [super::store::TABLE, &config.legacy_table, &config.rename_to] {
            let sql =
                "SELECT quote_ident(current_schema()) || '.' || quote_ident($1::text) AS text";
            let params = vec![FilterValue::String(table.to_string())];
            tracking.extend(text(engine, sql, params).await?);
        }
        let mut functions = BTreeSet::new();
        let mut triggers = BTreeSet::new();
        for object in &config.legacy_objects {
            let of = |own: &Option<String>| own.as_ref().map_or(schema.clone(), |s| quote_ident(s));
            let (found, sql, params) = match object {
                LegacyObject::Function { name, args, schema } => (
                    &mut functions,
                    "SELECT to_regprocedure($1::text)::oid::text AS text",
                    vec![format!("{}.{}({args})", of(schema), quote_ident(name))],
                ),
                LegacyObject::Trigger {
                    name,
                    table,
                    schema,
                } => (
                    &mut triggers,
                    "SELECT min(oid::bigint)::text AS text FROM pg_trigger \
                     WHERE tgrelid = to_regclass($1::text) AND tgname = $2::text",
                    vec![
                        format!("{}.{}", of(schema), quote_ident(table)),
                        name.clone(),
                    ],
                ),
            };
            let params = params.into_iter().map(FilterValue::String).collect();
            let oid = text(engine, sql, params).await?;
            found.extend(oid.and_then(|oid| oid.parse::<i64>().ok()));
        }

        let (version, mut objects) = read(engine).await?;
        objects.retain(|object| {
            let is_legacy = match object.kind.as_str() {
                "function" | "function comment" => functions.contains(&object.oid),
                "trigger" | "trigger comment" => triggers.contains(&object.oid),
                _ => false,
            };
            let key = (object.kind.clone(), object.name.clone());
            let is_tracking = object
                .relation
                .as_ref()
                .is_some_and(|r| tracking.contains(r));
            !is_tracking && !(is_legacy && !expected.objects.contains_key(&key))
        });
        let actual = Catalog::new(version, objects);
        let mut problems = expected.differences_with(&actual, Some(&schema));
        if !problems.is_empty() && expected.major() != actual.major() {
            problems.push(format!(
                "the snapshot is of PostgreSQL {} and the server is {}: some differences may \
                 only be how each writes a definition (take the snapshot on the same version)",
                expected.version, actual.version
            ));
        }
        Ok(problems)
    }
}
