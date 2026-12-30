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
//! grants, the versions and settings of extensions, prax's own comments on
//! views, or what a schema rarely has: operators, operator classes, casts,
//! base types, event triggers, publications, subscriptions, foreign servers,
//! and access methods and tablespaces.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use prax_postgres::{PgEngine, PgPoolBuilder};
use prax_query::filter::FilterValue;
use prax_query::row::{FromRow, RowError, RowRef};
use prax_query::traits::{Model, QueryEngine};

use crate::adopt::AdoptionConfig;
use crate::error::{MigrateResult, MigrationError};
use crate::file::MigrationFile;
use crate::retry::is_retryable_sql_state;
use crate::shadow::{ShadowConfig, ShadowDatabase};
use crate::step::{LegacyObject, MigrationStep};

use super::adopt::AdoptionVerifier;
use super::executor::in_transaction;
use super::store::quote_ident;

/// The name of a baseline's snapshot, in its directory.
pub const CATALOG_FILE: &str = "catalog.txt";

/// First line of a snapshot, before the server's version.
const HEADER: &str = "# prax catalog snapshot, PostgreSQL ";

/// Before the checksum of the baseline a snapshot is of.
const BASELINE: &str = "# Baseline checksum: ";

/// Session settings to read by: those PostgreSQL writes definitions by, which
/// qualifies every name with only the system's schema on the path.
const SETTINGS: [(&str, &str); 7] = [
    ("search_path", "pg_catalog"),
    ("TimeZone", "UTC"),
    ("DateStyle", "ISO, MDY"),
    ("IntervalStyle", "postgres"),
    ("extra_float_digits", "1"),
    ("quote_all_identifiers", "off"),
    // Less than `deadlock_timeout`: of a reader and a session changing the
    // schema that wait for each other, the reader gives way (see `objects`).
    ("lock_timeout", "300ms"),
];

/// First in a transaction that reads the catalog: with a snapshot of its own
/// it would find what has been dropped since each time it asks.
pub(super) const READ_COMMITTED: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";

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

/// The objects of `schemas`, or of all.
///
/// PostgreSQL writes definitions from the present state, and fails when an
/// object the query found has been dropped since, or is locked by a session
/// that changes it: then it is asked again. Not while this transaction holds
/// a lock that session may wait for: only the caller can let go of it.
async fn objects(
    engine: &PgEngine,
    schemas: Option<&BTreeSet<&str>>,
) -> MigrateResult<Vec<Object>> {
    let run = |sql: &'static str| async move {
        engine
            .batch_execute(sql)
            .await
            .map_err(MigrationError::from)
    };
    let schemas = match schemas {
        Some(schemas) => FilterValue::String(serde_json::json!(schemas).to_string()),
        None => FilterValue::Null,
    };
    let mut retries_left = 10;
    loop {
        run("SAVEPOINT prax_catalog").await?;
        let found = engine.query_many(OBJECTS, vec![schemas.clone()]).await;
        let error = match found.map_err(MigrationError::from) {
            Ok(objects) => {
                run("RELEASE SAVEPOINT prax_catalog").await?;
                return Ok(objects);
            }
            Err(error) => error,
        };
        let changing = matches!(
            error.sqlstate(),
            Some("40P01" | "55P03" | "XX000" | "42P01" | "42703" | "42704" | "42883" | "3F000")
        );
        if !changing {
            return Err(error);
        }
        run("ROLLBACK TO SAVEPOINT prax_catalog").await?;
        let is_locked = is_retryable_sql_state(error.sqlstate());
        if retries_left == 0 || (is_locked && holds_lock(engine).await?) {
            return Err(if is_locked { locked(error) } else { error });
        }
        retries_left -= 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Whether the transaction keeps every other session from a table.
async fn holds_lock(engine: &PgEngine) -> MigrateResult<bool> {
    let sql = "SELECT count(*)::text AS text FROM pg_catalog.pg_locks \
               WHERE pid = pg_catalog.pg_backend_pid() AND locktype = 'relation' \
               AND mode = 'AccessExclusiveLock' AND granted";
    Ok(text(engine, sql, Vec::new()).await?.as_deref() != Some("0"))
}

/// `error`, of a lock not had in time, with what to do about it.
fn locked(error: MigrationError) -> MigrationError {
    match error {
        MigrationError::Sql { message, sqlstate } => MigrationError::Sql {
            message: format!(
                "cannot read the database's catalog while another session is changing the \
                 schema; run this again when it is done: {message}"
            ),
            sqlstate,
        },
        other => other,
    }
}

/// The version of the server and the objects of `schemas`, or of all. In a
/// transaction, whose settings are the same after.
async fn read(
    engine: &PgEngine,
    schemas: Option<&BTreeSet<&str>>,
) -> MigrateResult<(String, Vec<Object>)> {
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
    let objects = objects(engine, schemas).await;
    let restored = set(engine, &before).await;
    // Its error comes first: it may have aborted the transaction, and then
    // nothing could be restored.
    let objects = objects?;
    restored?;
    Ok((version, objects))
}

/// The objects of a database: each one's definition by its kind and name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    version: String,
    /// The checksum of the baseline that built it.
    baseline: Option<String>,
    objects: BTreeMap<(String, String), Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    schema: Option<String>,
    definition: String,
}

impl Entry {
    fn new(kind: &str, schema: Option<String>, definition: String) -> Self {
        let is_sql = kind != "enum" && !kind.ends_with("comment");
        Self {
            schema,
            definition: if is_sql {
                cast_elements(&definition)
            } else {
                definition
            },
        }
    }
}

impl Catalog {
    fn new(version: String, objects: impl IntoIterator<Item = Object>) -> Self {
        let objects = objects.into_iter().map(|o| {
            let entry = Entry::new(&o.kind, o.schema, o.definition);
            ((o.kind, o.name), entry)
        });
        Self {
            version,
            baseline: None,
            objects: objects.collect(),
        }
    }

    /// The catalog of the database `engine` is connected to.
    pub async fn of_database(engine: &PgEngine) -> MigrateResult<Self> {
        let (version, objects) = if engine.in_transaction() {
            read(engine, None).await?
        } else {
            in_transaction(engine, |tx| async move {
                tx.batch_execute(READ_COMMITTED).await?;
                read(&tx, None).await
            })
            .await?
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
        let checksum = baseline.checksum.clone();
        let mut baseline = baseline.clone();
        baseline
            .steps
            .retain(|step| !matches!(step, MigrationStep::Rust { .. }));
        let mut shadow = ShadowDatabase::new(config);
        shadow.create().await?;
        let catalog = Self::built(&mut shadow, &baseline, schema).await;
        let dropped = shadow.drop().await;
        let mut catalog = catalog?;
        dropped?;
        catalog.baseline = Some(checksum);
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

    /// The schemas it has, or has something in.
    fn schemas(&self) -> BTreeSet<&str> {
        let schemas = self.objects.values();
        schemas.filter_map(|e| e.schema.as_deref()).collect()
    }

    /// How `actual` differs from this one, a line for each object, in the
    /// schemas this one has. An extension only `actual` has is
    /// no difference.
    #[must_use]
    pub fn differences(&self, actual: &Self) -> Vec<String> {
        self.differences_in(actual, &self.schemas())
    }

    /// [`Self::differences`], in the schemas `known`.
    fn differences_in(&self, actual: &Self, known: &BTreeSet<&str>) -> Vec<String> {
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

/// `sql` with every cast of an array of constants to its elements':
/// `(ARRAY['a'::x, 'b'::x])::text[]` is `ARRAY[('a'::x)::text, ('b'::x)::text]`.
/// PostgreSQL makes the first of `column IN ('a', 'b')` and the second of the
/// first, so a dump, once restored, is not what was dumped. Other elements
/// may be arrays, whose cast is not that of their elements.
fn cast_elements(sql: &str) -> String {
    const OPEN: &str = "(ARRAY[";
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(at) = find_unquoted(rest, |s| s.starts_with(OPEN)) {
        let (before, array) = rest.split_at(at);
        out.push_str(before);
        // The argument of a function.
        let is_call = before.ends_with(|c: char| c.is_alphanumeric() || "_\"$".contains(c));
        let body = &array[OPEN.len()..];
        let cast = find_unbracketed(body, |s| s.starts_with(']')).and_then(|end| {
            let of_type = body[end..].strip_prefix("])::")?;
            let name = &of_type[..of_type.find("[]")?];
            let is_name = |c: char| c.is_alphanumeric() || " _.\"(),".contains(c);
            let elements = cast_elements(&body[..end]);
            name.chars().all(is_name).then_some((elements, end, name))
        });
        match cast {
            Some((elements, end, name)) if !is_call && are_constants(&elements) => {
                out.push_str(&format!("ARRAY[{}]", with_cast(&elements, name)));
                rest = &body[end + "])::".len() + name.len() + "[]".len()..];
            }
            _ => {
                out.push_str(OPEN);
                rest = body;
            }
        }
    }
    out.push_str(rest);
    out
}

/// An array's `elements`, each cast to `name`; those of its arrays, for one.
fn with_cast(elements: &str, name: &str) -> String {
    let cast = |element| match elements_of(element) {
        Some(inner) => format!("ARRAY[{}]", with_cast(inner, name)),
        None => format!("({element})::{name}"),
    };
    let elements: Vec<_> = split(elements).into_iter().map(cast).collect();
    elements.join(", ")
}

/// Whether each of `elements`, or of its arrays, is a constant and no array
/// itself: `1`, `'x'::name`, or a cast of one.
fn are_constants(elements: &str) -> bool {
    fn is_constant(sql: &str) -> bool {
        let is_cast = |c: char| c.is_alphanumeric() || " _.\"(),:".contains(c);
        // `E'…'` has backslashes.
        let string = sql.strip_prefix('E').unwrap_or(sql);
        if string.starts_with('\'') {
            let end = find_unquoted(string, |s| !s.starts_with('\''));
            return end.is_none_or(|end| string[end..].chars().all(is_cast));
        }
        if let Some(inner) = sql.strip_prefix('(') {
            let Some(end) = find_unbracketed(inner, |s| s.starts_with(')')) else {
                return false;
            };
            return is_constant(&inner[..end]) && inner[end + 1..].chars().all(is_cast);
        }
        let (value, cast) = sql.split_at(sql.find("::").unwrap_or(sql.len()));
        let is_number = value.starts_with(|c: char| c.is_ascii_digit() || c == '-')
            && value
                .chars()
                .all(|c| c.is_ascii_digit() || "-.e+".contains(c));
        (is_number || ["NULL", "true", "false"].contains(&value)) && cast.chars().all(is_cast)
    }
    split(elements)
        .into_iter()
        .all(|element| elements_of(element).map_or_else(|| is_constant(element), are_constants))
}

/// The elements of `ARRAY[…]`.
fn elements_of(array: &str) -> Option<&str> {
    array.strip_prefix("ARRAY[")?.strip_suffix(']')
}

/// A list of `elements`, one by one.
fn split(elements: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = elements;
    while !rest.is_empty() {
        let end = find_unbracketed(rest, |s| s.starts_with(", ")).unwrap_or(rest.len());
        out.push(&rest[..end]);
        rest = rest[end..].strip_prefix(", ").unwrap_or_default();
    }
    out
}

/// Where in `sql`, outside its strings and quoted names, `is_it` first holds
/// for what follows.
fn find_unquoted(sql: &str, is_it: impl Fn(&str) -> bool) -> Option<usize> {
    let mut quote = None;
    for (i, c) in sql.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if is_it(&sql[i..]) => return Some(i),
            None if c == '\'' || c == '"' => quote = Some(c),
            None => {}
        }
    }
    None
}

/// [`find_unquoted`], outside the brackets `sql` opens too.
fn find_unbracketed(sql: &str, is_it: impl Fn(&str) -> bool) -> Option<usize> {
    let depth = std::cell::Cell::new(0);
    find_unquoted(sql, |s| {
        if depth.get() == 0 && is_it(s) {
            return true;
        }
        match s.as_bytes()[0] {
            b'(' | b'[' => depth.set(depth.get() + 1),
            b')' | b']' => depth.set(depth.get() - 1),
            _ => {}
        }
        false
    })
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
        if let Some(checksum) = &self.baseline {
            writeln!(f, "{BASELINE}{checksum}")?;
        }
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
        let baseline = text.lines().find_map(|line| line.strip_prefix(BASELINE));
        let mut objects = BTreeMap::new();
        for (n, line) in lines.enumerate().filter(|(_, l)| !l.starts_with('#')) {
            let fields: Vec<String> = line.split('\t').map(unescape).collect();
            let Ok([kind, schema, name, definition]) = <[String; 4]>::try_from(fields) else {
                return Err(invalid(format!("line {} is not an object", n + 2)));
            };
            let schema = Some(schema).filter(|s| !s.is_empty());
            let entry = Entry::new(&kind, schema, definition);
            objects.insert((kind, name), entry);
        }
        if objects.is_empty() {
            return Err(invalid("the snapshot is empty".to_string()));
        }
        Ok(Self {
            version: version.to_string(),
            baseline: baseline.map(str::to_string),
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

        let is_current = |checksum: &String| baseline.checksum_matches(checksum);
        if !expected.baseline.as_ref().is_some_and(is_current) {
            return Ok(vec![format!(
                "{} is not of this version of the baseline: write it again with \
                 `prax migrate snapshot`",
                path.display()
            )]);
        }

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

        let mut schemas = expected.schemas();
        schemas.insert(&schema);
        let (version, mut objects) = read(engine, Some(&schemas)).await?;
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
        let mut problems = expected.differences_in(&actual, &schemas);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A cast of an array is one of its elements, wherever it is, and what
    /// only looks like one is left.
    #[test]
    fn a_cast_array_is_an_array_of_casts() {
        for (written, settled) in [
            (
                "CHECK (((s)::text = ANY ((ARRAY['x, y'::character varying, \
                 'it''s ]'::character varying])::text[])))",
                "CHECK (((s)::text = ANY (ARRAY[('x, y'::character varying)::text, \
                 ('it''s ]'::character varying)::text])))",
            ),
            (
                "(ARRAY[-1.5, NULL::x])::numeric(10,2)[] || (ARRAY[1])::\"My\".\"T\"[]",
                "ARRAY[(-1.5)::numeric(10,2), (NULL::x)::numeric(10,2)] || \
                 ARRAY[(1)::\"My\".\"T\"]",
            ),
            (
                "(ARRAY[E'a\\\\b'::x, ('c'::x)::y])::text[]",
                "ARRAY[(E'a\\\\b'::x)::text, (('c'::x)::y)::text]",
            ),
            (
                "(ARRAY[ARRAY[1, 2], ARRAY[3]])::bigint[]",
                "ARRAY[ARRAY[(1)::bigint, (2)::bigint], ARRAY[(3)::bigint]]",
            ),
            (
                "(ARRAY[(ARRAY[1])::text[]])::x[]",
                "ARRAY[ARRAY[((1)::text)::x]]",
            ),
        ] {
            assert_eq!(cast_elements(written), settled);
            assert_eq!(cast_elements(settled), settled);
        }
        for kept in [
            "x = ANY (ARRAY[1, 2])",
            // These may be arrays, whose cast to text is another thing.
            "(ARRAY[a, b])::text[]",
            "(ARRAY['x'::text, a])::text[]",
            "(ARRAY['{x}'::text[]])::text[]",
            "(ARRAY[f('x'::text)])::text[]",
            "(ARRAY['x'::text || a])::text[]",
            "'(ARRAY[1])::text[]'::text",
            "(ARRAY[1])[1]",
            "(ARRAY[1, 2",
            "(ARRAY[1])::text",
            "(ARRAY[1])::int + x[]",
            "f(ARRAY[1])::text[]",
            "",
        ] {
            assert_eq!(cast_elements(kept), kept);
        }
    }

    /// A snapshot says which baseline it is of.
    #[test]
    fn a_snapshot_keeps_its_baselines_checksum() {
        let text = format!("{HEADER}16.1\n{BASELINE}abc\nschema\ta\ta\t\n");
        let catalog: Catalog = text.parse().unwrap();
        assert_eq!(catalog.baseline.as_deref(), Some("abc"));
        assert_eq!(catalog.to_string().parse::<Catalog>().unwrap(), catalog);
    }
}
