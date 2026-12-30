//! Column types as MySQL, MariaDB and SQL Server report them.
//!
//! Introspection reads a column as the scalar type a schema gives it
//! (`varchar(64)` is a `String`), which says nothing of its length. The type
//! as the database spells it is kept beside it, so that a field with a
//! `@db.*` type can be compared with the column it created.

use prax_schema::Schema;
use prax_schema::ast::{
    Attribute, AttributeArg, AttributeValue, Field, Ident, IndexField, RawSql, Span,
};

use crate::dialect::SqlBackend;

/// The attribute an introspected field carries its column's type in. No
/// schema declares it.
const COLUMN_TYPE: &str = "prax.columnType";

/// The type of a MariaDB `JSON` column, a `longtext` checked to be JSON, as
/// [`record_column_type`] takes it. MySQL reports its own `json` type in
/// lower case; unlike that one, this is also the text a `String` declares.
pub const MARIADB_JSON: &str = "JSON";

/// Record that `column` of `table` in `schema`, read from a MySQL, MariaDB,
/// SQL Server or SQLite database, is of type `sql_type` there
/// (`varchar(64)`, `decimal(10,2)`), for
/// [`SchemaDiffer`](crate::SchemaDiffer) to compare with the `@db.*` type a
/// target schema gives it.
///
/// `options` is what else (`COLLATE ...`, `COMMENT '...'`, last MariaDB's
/// `CHECK (...)`, or nothing) has to be said to state the column again as it
/// is, which MySQL and SQL Server need to change its nullability; `None`
/// when it cannot be.
///
/// A field without a recorded type is compared by its scalar type alone, and
/// so is one the target gives no `@db.*` type: a plain `String` accepts a
/// column of any length.
pub fn record_column_type(
    schema: &mut Schema,
    table: &str,
    column: &str,
    sql_type: &str,
    options: Option<&str>,
) {
    let span = Span::new(0, 0);
    if let Some(field) = field_mut(schema, table, column) {
        let args = std::iter::once(sql_type)
            .chain(options)
            .map(|text| AttributeArg::positional(AttributeValue::String(text.to_string()), span))
            .collect();
        field
            .attributes
            .push(Attribute::new(Ident::new(COLUMN_TYPE, span), args, span));
    }
}

/// The attribute of an introspected field whose default nobody declared.
const IMPLICIT_DEFAULT: &str = "prax.implicitDefault";

/// Record that the default of `column` of `table` in `schema`, and its `ON
/// UPDATE`, are the ones MySQL gives a required `TIMESTAMP` declared without
/// (`explicit_defaults_for_timestamp` is off): a target schema that gives
/// the column no default matches it.
pub fn record_implicit_default(schema: &mut Schema, table: &str, column: &str) {
    if let Some(field) = field_mut(schema, table, column) {
        let span = Span::new(0, 0);
        let name = Ident::new(IMPLICIT_DEFAULT, span);
        field
            .attributes
            .push(Attribute::new(name, Vec::new(), span));
    }
}

/// Whether [`record_implicit_default`] recorded `field`.
pub(crate) fn has_implicit_default(field: &Field) -> bool {
    field.has_attribute(IMPLICIT_DEFAULT)
}

/// Whether `field`, read from a MySQL or SQL Server database, is a computed
/// column: [`record_column_type`] was told that it cannot be stated again.
pub(crate) fn is_computed(field: &Field) -> bool {
    recorded(field).is_some_and(|r| r.options.is_none())
}

/// The attribute of an introspected field that something depends on.
const DEPENDENT: &str = "prax.dependent";

/// Record that `name`, a `kind` of thing, depends on `column` of `table` in
/// `schema`, read from a SQL Server database, which refuses some changes of
/// the column while it is there: an `index` (one a schema cannot say all
/// of), `statistics`, a `primary key`, a `foreign key`, a `referencing
/// foreign key`, a `check`, or an `expression` (a computed column, a view, a
/// function).
pub fn record_column_dependent(
    schema: &mut Schema,
    table: &str,
    column: &str,
    kind: &str,
    name: &str,
) {
    if let Some(field) = field_mut(schema, table, column) {
        let span = Span::new(0, 0);
        let args = [kind, name]
            .map(|text| AttributeArg::positional(AttributeValue::String(text.to_string()), span));
        field.attributes.push(Attribute::new(
            Ident::new(DEPENDENT, span),
            args.to_vec(),
            span,
        ));
    }
}

/// What [`record_column_dependent`] recorded of `field`: kinds and names.
pub(crate) fn dependents(field: &Field) -> impl Iterator<Item = (&str, &str)> {
    field
        .attributes
        .iter()
        .filter(|a| a.is(DEPENDENT))
        .filter_map(|a| {
            let text = |i: usize| a.args.get(i)?.value.as_string();
            Some((text(0)?, text(1)?))
        })
}

/// A change of a SQL Server column's type or nullability.
#[derive(Clone, Copy, Default)]
pub(crate) struct MssqlChange {
    /// To another type than a shorter or longer one of the same.
    retyped: bool,
    shortened: bool,
    lengthened: bool,
    /// To `NOT NULL`.
    required: bool,
    /// To `NULL`.
    optional: bool,
}

impl MssqlChange {
    /// The change of a column of type `old` to `new` (`None`: the same),
    /// each as the differ or the server spells it, and of its nullability to
    /// `nullable`, if that changes.
    pub(crate) fn new(old: &str, new: Option<&str>, nullable: Option<bool>) -> Self {
        let mut change = Self {
            required: nullable == Some(false),
            optional: nullable == Some(true),
            ..Self::default()
        };
        let spelled = |sql_type: &str| {
            let sql_type = sql_type.split(" COLLATE ").next().unwrap_or(sql_type);
            mssql_canonical(&crate::sql::mssql_column_type(sql_type, true))
        };
        let Some(new) = new.map(spelled).filter(|new| *new != spelled(old)) else {
            return change;
        };
        let ((old_name, old_args, _), (new_name, new_args, _)) =
            (split(&spelled(old)), split(&new));
        let length = |args: &[String]| args.first().and_then(|a| a.parse::<u32>().ok());
        match (length(&old_args), length(&new_args)) {
            (Some(old), Some(new))
                if old_name == new_name && old_name.contains("var") && old != new =>
            {
                change.shortened = new < old;
                change.lengthened = new > old;
            }
            _ => change.retyped = true,
        }
        change
    }

    /// Whether SQL Server refuses it while a dependent of `kind` (see
    /// [`record_column_dependent`]) is there.
    pub(crate) fn is_refused_under(self, kind: &str) -> bool {
        self.retyped
            || match kind {
                "index" | "statistics" => self.shortened || self.required,
                "primary key" => self.shortened || self.optional,
                "foreign key" => self.shortened || self.lengthened,
                "referencing foreign key" => self.shortened || self.lengthened || self.required,
                "check" => false,
                _ => self.shortened || self.lengthened || self.required || self.optional,
            }
    }
}

/// The name [`record_server_version`] keeps the version under.
const SERVER_VERSION: &str = "prax.serverVersion";

/// Record the version (`SELECT VERSION()`) of the MySQL or MariaDB server
/// `schema` was read from.
pub fn record_server_version(schema: &mut Schema, version: &str) {
    schema.add_raw_sql(RawSql::new(SERVER_VERSION, version));
}

/// The release of a MySQL or MariaDB server.
pub(crate) struct MySqlServer<'a> {
    pub(crate) version: &'a str,
    is_mariadb: bool,
    release: (u32, u32, u32),
}

impl<'a> MySqlServer<'a> {
    /// The server [`record_server_version`] recorded for `schema`.
    pub(crate) fn of(schema: &'a Schema) -> Option<Self> {
        let recorded = schema.raw_sql.iter().find(|r| r.name == SERVER_VERSION)?;
        let version = recorded.sql.as_str();
        let is_mariadb = version.contains("MariaDB");
        // An old replication prefix: `5.5.5-10.6.12-MariaDB`.
        let release = match version.strip_prefix("5.5.5-") {
            Some(rest) if is_mariadb => rest,
            _ => version,
        };
        let mut parts = release
            .split(|c: char| !c.is_ascii_digit())
            .map(|part| part.parse().unwrap_or(0));
        let mut part = || parts.next().unwrap_or(0);
        Some(Self {
            version,
            is_mariadb,
            release: (part(), part(), part()),
        })
    }

    /// Whether a default may be an expression, the only kind a text, blob or
    /// JSON column can have.
    pub(crate) fn has_expression_defaults(&self) -> bool {
        let since = if self.is_mariadb {
            (10, 2, 1)
        } else {
            (8, 0, 13)
        };
        self.release >= since
    }

    /// Whether one statement can be run with
    /// `explicit_defaults_for_timestamp`, by `SET STATEMENT`: on MariaDB,
    /// since the variable can be set.
    pub(crate) fn sets_explicit_timestamps(&self) -> bool {
        let (major, minor, patch) = self.release;
        let since = match (major, minor) {
            (10, 3) => 36,
            (10, 4) => 26,
            (10, 5) => 17,
            (10, 6) => 9,
            (10, 7) => 5,
            (10, 8) => 4,
            _ => 0,
        };
        self.is_mariadb && (major, minor) >= (10, 3) && patch >= since
    }
}

/// The attribute of an introspected model whose server ignores `DESC`.
const UNORDERED_INDEXES: &str = "prax.unorderedIndexes";

/// Record that the server of `table` in `schema` takes a `DESC` index column
/// but indexes it ascending, as MySQL before 8.0 does: the order a target
/// schema gives its indexes' columns is not compared.
pub fn record_unordered_indexes(schema: &mut Schema, table: &str) {
    if let Some(model) = schema.models.values_mut().find(|m| m.table_name() == table) {
        let span = Span::new(0, 0);
        let name = Ident::new(UNORDERED_INDEXES, span);
        model
            .attributes
            .push(Attribute::new(name, Vec::new(), span));
    }
}

/// The attribute of an introspected model that has an index of a foreign
/// key's own.
const FOREIGN_KEY_INDEX: &str = "prax.foreignKeyIndex";

/// Record that `table` in `schema`, read from a MySQL database, has the index
/// the server makes for foreign key `name`, which is not one of the schema's:
/// the foreign key needs no other.
pub fn record_foreign_key_index(schema: &mut Schema, table: &str, name: &str) {
    if let Some(model) = schema.models.values_mut().find(|m| m.table_name() == table) {
        let span = Span::new(0, 0);
        let value = AttributeValue::String(name.to_string());
        model.attributes.push(Attribute::new(
            Ident::new(FOREIGN_KEY_INDEX, span),
            vec![AttributeArg::positional(value, span)],
            span,
        ));
    }
}

/// The foreign keys of `model` that [`record_foreign_key_index`] recorded.
pub(crate) fn foreign_key_indexes(model: &prax_schema::ast::Model) -> Vec<String> {
    let recorded = model.attributes.iter().filter(|a| a.is(FOREIGN_KEY_INDEX));
    recorded
        .filter_map(|a| a.first_arg()?.as_string().map(str::to_string))
        .collect()
}

/// `target` with the index columns of each table that `source` records with
/// [`record_unordered_indexes`] ascending, as the server has them; `None`
/// when that changes nothing.
pub(crate) fn as_unordered(source: &Schema, target: &Schema) -> Option<Schema> {
    let mut out: Option<Schema> = None;
    for (name, model) in &target.models {
        let is_unordered = source
            .models
            .values()
            .any(|m| m.table_name() == model.table_name() && m.has_attribute(UNORDERED_INDEXES));
        if !is_unordered {
            continue;
        }
        for (i, attribute) in model.attributes.iter().enumerate() {
            for (j, arg) in attribute.args.iter().enumerate() {
                let AttributeValue::IndexFieldList(fields) = &arg.value else {
                    continue;
                };
                let fields = fields
                    .iter()
                    .map(|f| IndexField::asc(f.name.clone()))
                    .collect();
                let schema = out.get_or_insert_with(|| target.clone());
                if let Some(model) = schema.models.get_mut(name) {
                    model.attributes[i].args[j].value = AttributeValue::from_index_fields(fields);
                }
            }
        }
    }
    out
}

/// The field of `column` of `table`.
fn field_mut<'a>(schema: &'a mut Schema, table: &str, column: &str) -> Option<&'a mut Field> {
    let model = schema
        .models
        .values_mut()
        .find(|m| m.table_name() == table)?;
    model
        .fields
        .values_mut()
        .find(|f| !f.is_relation() && crate::diff::field_column_name(f) == column)
}

/// `definition`, a type and options, without the `CHECK (...)` that ends it,
/// and that `CHECK`: MariaDB wants it after everything else.
pub(crate) fn split_check(definition: &str) -> (&str, Option<&str>) {
    let mut in_quotes = false;
    for (at, c) in definition.char_indices() {
        if c == '\'' {
            in_quotes = !in_quotes;
        } else if !in_quotes
            && definition[at..].starts_with("CHECK (")
            && (at == 0 || definition[..at].ends_with(' '))
        {
            return (definition[..at].trim_end(), Some(&definition[at..]));
        }
    }
    (definition, None)
}

/// `definition`, of a column to be MariaDB's `JSON`, whose `CHECK`, if it has
/// one, asks for JSON too: `JSON` alone brings that check, but not to a
/// column that states one.
pub(crate) fn with_json_check(definition: &str, column: &str) -> String {
    match split_check(definition) {
        (rest, Some(check)) => {
            let condition = check.strip_prefix("CHECK ").unwrap_or(check);
            let column = column.replace('`', "``");
            format!("{rest} CHECK (json_valid(`{column}`) and {condition})")
                .trim_start()
                .to_string()
        }
        (_, None) => definition.to_string(),
    }
}

/// The options of [`record_column_type`] one by one: `COMMENT`, whose text
/// may hold any of the others, comes last but for `CHECK`.
fn split_options(options: &str) -> Vec<&str> {
    let (options, check) = split_check(options);
    let (options, comment) = match options.find("COMMENT '") {
        Some(at) => options.split_at(at),
        None => (options, ""),
    };
    let mut split = Vec::new();
    let mut rest = options.trim();
    while !rest.is_empty() {
        let words = match rest {
            r if r.starts_with("ON UPDATE ") => 3,
            r if r.starts_with("COLLATE ") => 2,
            _ => 1,
        };
        let end = rest
            .match_indices(' ')
            .nth(words - 1)
            .map_or(rest.len(), |(at, _)| at);
        split.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    if !comment.is_empty() {
        split.push(comment);
    }
    split.extend(check);
    split
}

/// The type of an `ENUM` column of MySQL type `sql_type` that also takes
/// `values`, its own staying first, if it does not already; and those of
/// `values` it has in another case, which are left out: most collations take
/// the two for one. `None` for a column of another type.
pub(crate) fn enum_with(sql_type: &str, values: &[&str]) -> Option<(Option<String>, Vec<String>)> {
    let is_enum = sql_type
        .get(..5)
        .is_some_and(|name| name.eq_ignore_ascii_case("enum("));
    let end = sql_type.rfind(')').filter(|_| is_enum)?;
    // Each value as the type spells it, quotes and backslashes doubled.
    let mut existing = Vec::new();
    let mut rest = &sql_type[5..end];
    while let Some(start) = rest.find('\'') {
        let mut close = start + 1;
        while let Some(at) = rest[close..].find('\'') {
            close += at + 1;
            if !rest[close..].starts_with('\'') {
                break;
            }
            close += 1;
        }
        existing.push(&rest[start..close]);
        rest = &rest[close..];
    }
    let mut added = String::new();
    let mut other_case = Vec::new();
    for value in values {
        let quoted = format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"));
        if existing.contains(&quoted.as_str()) {
            continue;
        }
        if existing
            .iter()
            .any(|e| e.to_lowercase() == quoted.to_lowercase())
        {
            other_case.push((*value).to_string());
        } else {
            added.push(',');
            added.push_str(&quoted);
        }
    }
    let widened =
        (!added.is_empty()).then(|| format!("{}{added}{}", &sql_type[..end], &sql_type[end..]));
    Some((widened, other_case))
}

/// What [`record_column_type`] recorded of a column.
#[derive(Clone, Copy)]
pub(crate) struct Recorded<'a> {
    /// The column's type.
    pub(crate) sql_type: &'a str,
    options: Option<&'a str>,
}

impl Recorded<'_> {
    /// The type and options, to state the column again; its `ON UPDATE` only
    /// if `on_update`.
    pub(crate) fn restated(&self, on_update: bool) -> Option<String> {
        let mut parts = vec![self.sql_type];
        parts.extend(
            split_options(self.options?)
                .into_iter()
                .filter(|o| on_update || !o.starts_with("ON UPDATE ")),
        );
        Some(parts.join(" "))
    }

    /// `declared` (a type as the differ names it) as the generator of
    /// `backend` is to write it for this column: with the options of the
    /// column that it can keep.
    pub(crate) fn retyped(&self, backend: SqlBackend, declared: &str, on_update: bool) -> String {
        let Some(options) = self.options.filter(|o| !o.is_empty()) else {
            return declared.to_string();
        };
        match backend {
            // `MYSQL_TEXT` is the generator's to write.
            SqlBackend::MySql if declared == MYSQL_TEXT => retyped(declared, options, on_update),
            SqlBackend::MySql => {
                retyped(&crate::sql::mysql_column_type(declared), options, on_update)
            }
            // A `String`'s length depends on the column's keys: the type is
            // left as the differ names it, and only text has a `COLLATE`.
            SqlBackend::Mssql => {
                let created = crate::sql::mssql_column_type(declared, false).to_ascii_lowercase();
                if created.contains("char") {
                    format!("{declared} {options}")
                } else {
                    declared.to_string()
                }
            }
            SqlBackend::Sqlite | SqlBackend::Postgres | SqlBackend::DuckDb => declared.to_string(),
        }
    }
}

/// `created`, the type a column recorded with `options` is given instead of
/// its own, with those of its options the type can have: a `COLLATE` for
/// text, `AUTO_INCREMENT` for a number, and `ON UPDATE` for a time, at its
/// precision; unless `on_update` is false.
fn retyped(created: &str, options: &str, on_update: bool) -> String {
    let (name, ..) = split(created);
    let name = name.split_whitespace().next().unwrap_or_default();
    let mut parts = vec![created.to_string()];
    for option in split_options(options) {
        if option.starts_with("COLLATE ") {
            if name.ends_with("char") || name.ends_with("text") || name == "enum" {
                parts.push(option.to_string());
            }
        } else if option.starts_with("ON UPDATE ") {
            if on_update && matches!(name, "timestamp" | "datetime") {
                let precision = mysql_time_precision(created)
                    .map(|p| format!("({p})"))
                    .unwrap_or_default();
                parts.push(format!("ON UPDATE CURRENT_TIMESTAMP{precision}"));
            }
        } else if option == "AUTO_INCREMENT" {
            if name.ends_with("int") || name == "integer" {
                parts.push(option.to_string());
            }
        } else {
            parts.push(option.to_string());
        }
    }
    parts.join(" ")
}

/// What [`record_column_type`] recorded for `field`.
pub(crate) fn recorded(field: &Field) -> Option<Recorded<'_>> {
    let attribute = field.get_attribute(COLUMN_TYPE)?;
    let text = |i: usize| attribute.args.get(i)?.value.as_string();
    Some(Recorded {
        sql_type: text(0)?,
        options: text(1),
    })
}

/// Whether a column `backend` reports as `read` is of the type it creates
/// for `declared` (a type as the differ names it). `None` for a backend
/// whose types are not recorded.
pub(crate) fn is_type(backend: SqlBackend, declared: &str, read: &str) -> Option<bool> {
    let (created, canonical): (String, fn(&str) -> String) = match backend {
        SqlBackend::MySql => (crate::sql::mysql_column_type(declared), mysql_canonical),
        SqlBackend::Mssql => (
            crate::sql::mssql_column_type(declared, false),
            mssql_canonical,
        ),
        SqlBackend::Sqlite => (crate::sql::sqlite_column_type(declared), sqlite_canonical),
        SqlBackend::Postgres | SqlBackend::DuckDb => return None,
    };
    let created = canonical(&created);
    // A `TEXT` is not made of a column that holds more, and MariaDB's JSON
    // is a `longtext`.
    if backend == SqlBackend::MySql
        && ((created == MYSQL_TEXT
            && (read == MARIADB_JSON || matches!(read, "mediumtext" | "longtext")))
            || (created == "longtext" && read == MARIADB_JSON))
    {
        return Some(true);
    }
    Some(created == canonical(read))
}

/// MySQL's `TEXT` as `@db.Text` declares it: in lower case, as MySQL reports
/// it, for `TEXT` is what the differ names a plain `String`, which MySQL
/// gets as `VARCHAR(255)`.
pub(crate) const MYSQL_TEXT: &str = "text";

/// Whether MySQL takes a default for a column of type `sql_type` only as an
/// expression in parentheses (since 8.0.13; before, not at all).
pub(crate) fn mysql_default_is_expression(sql_type: &str) -> bool {
    let (name, ..) = split(sql_type);
    let name = name.split_whitespace().next().unwrap_or_default();
    name.ends_with("text") || name.ends_with("blob") || name == "json"
}

/// The fractional seconds a MySQL `TIMESTAMP` or `DATETIME` keeps, if
/// `sql_type`, options included, is one and gives it any.
pub(crate) fn mysql_time_precision(sql_type: &str) -> Option<&str> {
    let name_end = sql_type.find(|c: char| !c.is_ascii_alphanumeric())?;
    let (name, rest) = sql_type.split_at(name_end);
    let is_time = ["timestamp", "datetime"]
        .iter()
        .any(|t| name.eq_ignore_ascii_case(t));
    let (precision, _) = rest.strip_prefix('(')?.split_once(')')?;
    (is_time && precision != "0").then_some(precision)
}

/// `default`, of a column of type `sql_type`, in the form defaults are
/// compared in on `backend`, whose spellings of one are the same: `TRUE` is
/// `1`, `getdate()` is `CURRENT_TIMESTAMP`, and `(UUID())` is the
/// `gen_random_uuid()` a `uuid()` renders as.
pub(crate) fn canonical_default(backend: SqlBackend, default: String, sql_type: &str) -> String {
    let mut text = default.trim();
    while let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        // `(a) + (b)` is not in parentheses.
        if inner.find(')') < inner.find('(') {
            break;
        }
        text = inner.trim();
    }
    let lower = text.to_ascii_lowercase();
    let now = match backend {
        SqlBackend::MySql => {
            let precision = mysql_time_precision(sql_type).unwrap_or_default();
            ["current_timestamp", "now"].iter().any(|name| {
                lower.strip_prefix(name).is_some_and(|args| {
                    args == "()" || args.is_empty() || args == format!("({precision})")
                })
            })
        }
        SqlBackend::Mssql => lower == "getdate()" || lower == "current_timestamp",
        SqlBackend::Sqlite => lower == "current_timestamp",
        SqlBackend::Postgres | SqlBackend::DuckDb => return default,
    };
    match lower.as_str() {
        _ if now => "CURRENT_TIMESTAMP",
        "true" => "1",
        "false" => "0",
        "uuid()" | "newid()" | "gen_random_uuid()" => "gen_random_uuid()",
        _ if backend == SqlBackend::MySql => {
            if let Some(number) = mysql_bit_literal(text) {
                return number;
            }
            let utc = mysql_utc_literal(text, sql_type);
            let text = utc.as_deref().unwrap_or(text);
            return mysql_time_literal(text, sql_type).unwrap_or_else(|| text.to_string());
        }
        _ => text,
    }
    .to_string()
}

/// The number `default` is, if it is a bit literal (`b'101'`), as MySQL
/// reports the default of a `BIT` column.
fn mysql_bit_literal(default: &str) -> Option<String> {
    let bits = default.strip_prefix(['b', 'B'])?;
    let bits = bits.strip_prefix('\'')?.strip_suffix('\'')?;
    u64::from_str_radix(bits, 2).ok().map(|n| n.to_string())
}

/// `default`, a string literal of a time with a zone (`Z`, `+02:00`), as the
/// same time in UTC without one, for a `DATETIME` or `TIMESTAMP` column, and
/// as its date for a `DATE`, or its time of day for a `TIME`: a zone is an
/// error there, but for an offset since MySQL 8.0.19. `None` for any other
/// default.
pub(crate) fn mysql_utc_literal(default: &str, sql_type: &str) -> Option<String> {
    let created = crate::sql::mysql_column_type(sql_type).to_ascii_lowercase();
    let is_date = created == "date";
    let is_time = created == "time" || created.starts_with("time(");
    if !is_date && !is_time && !created.starts_with("datetime") && !created.starts_with("timestamp")
    {
        return None;
    }
    let text = default.strip_prefix('\'')?.strip_suffix('\'')?;
    let (date, clock) = match text.split_once([' ', 'T', 't']) {
        Some(parts) => parts,
        // Of a time alone, the date it moves does not matter.
        None if is_time => ("2000-01-01", text),
        None => return None,
    };
    let zone_at = clock.find(['Z', 'z', '+', '-'])?;
    let (clock, zone) = clock.split_at(zone_at);
    let number = |text: &str| -> Option<i64> {
        let is_number = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        text.parse().ok().filter(|_| is_number)
    };
    let offset = if zone.eq_ignore_ascii_case("z") {
        0
    } else {
        let digits = zone[1..].replace(':', "");
        if !digits.is_ascii() {
            return None;
        }
        let (hours, minutes) = match digits.len() {
            2 => (number(&digits)?, 0),
            4 => (number(&digits[..2])?, number(&digits[2..])?),
            _ => return None,
        };
        (hours * 60 + minutes) * if zone.starts_with('-') { -1 } else { 1 }
    };

    let mut parts = date.split('-').map(number);
    let mut part = || parts.next().flatten();
    let (mut year, mut month, mut day) = (part()?, part()?, part()?);
    // The seconds, and their fraction, are the same in any zone.
    let mut parts = clock.trim_end().splitn(3, ':');
    let (hour, minute) = (number(parts.next()?)?, number(parts.next()?)?);
    let seconds = parts.next().unwrap_or("00");
    let time = hour * 60 + minute - offset;
    let days_in = |year: i64, month: i64| match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    // An offset is less than a day: the date moves by one at most.
    if time < 0 {
        day -= 1;
    } else if time >= 24 * 60 {
        day += 1;
    }
    if day < 1 {
        (year, month) = if month == 1 {
            (year - 1, 12)
        } else {
            (year, month - 1)
        };
        day = days_in(year, month);
    } else if day > days_in(year, month) && time >= 24 * 60 {
        (year, month) = if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        };
        day = 1;
    }
    if is_date {
        return Some(format!("'{year:04}-{month:02}-{day:02}'"));
    }
    let time = time.rem_euclid(24 * 60);
    if is_time {
        return Some(format!("'{:02}:{:02}:{seconds}'", time / 60, time % 60));
    }
    Some(format!(
        "'{year:04}-{month:02}-{day:02} {:02}:{:02}:{seconds}'",
        time / 60,
        time % 60
    ))
}

/// `default`, a string literal, as MySQL completes it for a column of type
/// `sql_type`, if that holds a time: `'2020-1-1'` is `'2020-01-01
/// 00:00:00'`. Zeros that end a fraction are left out. `None` for another
/// column, or a literal of another form (with a time zone, say).
fn mysql_time_literal(default: &str, sql_type: &str) -> Option<String> {
    let text = default.strip_prefix('\'')?.strip_suffix('\'')?;
    let created = crate::sql::mysql_column_type(sql_type).to_ascii_lowercase();
    let name = created.split(['(', ' ']).next().unwrap_or_default();
    let numbers = |text: &str, separator: char, widths: [usize; 3]| {
        let mut parts = text.split(separator);
        let padded: Option<Vec<String>> = widths
            .iter()
            .map(|width| {
                let part = parts.next().unwrap_or("0");
                let is_number = !part.is_empty()
                    && part.len() <= *width
                    && part.bytes().all(|b| b.is_ascii_digit());
                is_number.then(|| format!("{part:0>width$}"))
            })
            .collect();
        padded
            .filter(|_| parts.next().is_none())
            .map(|p| p.join(&separator.to_string()))
    };
    let time = |text: &str| {
        let (time, fraction) = text.split_once('.').unwrap_or((text, ""));
        let fraction = fraction.trim_end_matches('0');
        if !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let time = numbers(time, ':', [2, 2, 2])?;
        Some(if fraction.is_empty() {
            time
        } else {
            format!("{time}.{fraction}")
        })
    };
    match name {
        "datetime" | "timestamp" => {
            let (date, clock) = text.split_once([' ', 'T']).unwrap_or((text, "0:0"));
            let date = numbers(date, '-', [4, 2, 2])?;
            Some(format!("'{date} {}'", time(clock)?))
        }
        // `10` alone is ten seconds.
        "time" if text.contains(':') => Some(format!("'{}'", time(text)?)),
        _ => None,
    }
}

/// `NAME(args) rest` in lower case, as `(name, args, rest)`.
fn split(sql_type: &str) -> (String, Vec<String>, String) {
    let lower = sql_type.trim().to_ascii_lowercase();
    match lower.split_once('(') {
        Some((name, tail)) => {
            let (args, rest) = tail.split_once(')').unwrap_or((tail, ""));
            (
                name.trim().to_string(),
                args.split(',').map(|a| a.trim().to_string()).collect(),
                rest.trim().to_string(),
            )
        }
        None => (lower, Vec::new(), String::new()),
    }
}

fn join(name: &str, args: &[String], rest: &str) -> String {
    let mut out = name.to_string();
    if !args.is_empty() {
        out.push_str(&format!("({})", args.join(",")));
    }
    if !rest.is_empty() {
        out.push_str(&format!(" {rest}"));
    }
    out
}

/// `args` with those left out taken from the end of `defaults`.
fn with_defaults(mut args: Vec<String>, defaults: &[&str]) -> Vec<String> {
    for default in defaults.iter().skip(args.len()) {
        args.push((*default).to_string());
    }
    args
}

/// One spelling per MySQL type: synonyms, the display width MariaDB and
/// MySQL 5.7 give integers (but `tinyint(1)`, a boolean), and what a
/// missing length or precision means.
fn mysql_canonical(sql_type: &str) -> String {
    let (name, args, rest) = split(sql_type);
    let (name, args) = match name.as_str() {
        "bool" | "boolean" => ("tinyint", vec!["1".to_string()]),
        "tinyint" if args == ["1"] => ("tinyint", args),
        "integer" => ("int", Vec::new()),
        "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "year" => {
            (name.as_str(), Vec::new())
        }
        "real" | "double precision" => ("double", args),
        "decimal" | "numeric" => ("decimal", with_defaults(args, &["10", "0"])),
        "nvarchar" => ("varchar", args),
        "char" | "binary" | "bit" => (name.as_str(), with_defaults(args, &["1"])),
        "time" | "datetime" | "timestamp" => (name.as_str(), with_defaults(args, &["0"])),
        other => (other, args),
    };
    join(name, &args, &rest)
}

/// One spelling per SQL Server type; see [`mysql_canonical`].
fn mssql_canonical(sql_type: &str) -> String {
    let (name, args, rest) = split(sql_type);
    let (name, args) = match name.as_str() {
        "integer" => ("int", args),
        "decimal" | "numeric" => ("decimal", with_defaults(args, &["18", "0"])),
        "double precision" => ("float", args),
        "char" | "varchar" | "nchar" | "nvarchar" | "binary" | "varbinary" => {
            (name.as_str(), with_defaults(args, &["1"]))
        }
        "time" | "datetime2" | "datetimeoffset" => (name.as_str(), with_defaults(args, &["7"])),
        other => (other, args),
    };
    join(name, &args, &rest)
}

/// SQLite keeps a type as it was declared: only case and spaces vary.
fn sqlite_canonical(sql_type: &str) -> String {
    let (name, args, rest) = split(sql_type);
    join(&name, &args, &rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SchemaDiff, SchemaDiffer};

    fn schema(field: &str) -> Schema {
        prax_schema::parse_schema(&format!("model T {{\n  id Int @id\n  {field}\n}}\n")).unwrap()
    }

    /// The diff from a database whose column `a`, read as `source`, is a
    /// `read` there, to a schema declaring `target`.
    fn diff(backend: SqlBackend, source: &str, read: &str, target: &str) -> SchemaDiff {
        let mut source = schema(source);
        record_column_type(&mut source, "T", "a", read, Some(""));
        SchemaDiffer::new(schema(target))
            .with_backend(backend)
            .with_source(source)
            .diff()
            .unwrap()
    }

    /// The types each server reports for the columns prax creates, MySQL
    /// 5.7's and MariaDB's integer widths included, and types that differ.
    #[test]
    fn a_reported_type_is_the_declared_one() {
        for (backend, declared, read, same) in [
            (SqlBackend::MySql, "VARCHAR(64)", "varchar(64)", true),
            (SqlBackend::MySql, "VARCHAR(64)", "varchar(65)", false),
            (SqlBackend::MySql, "VARCHAR(64)", "char(64)", false),
            (SqlBackend::MySql, "NVARCHAR(64)", "varchar(64)", true),
            (SqlBackend::MySql, "DECIMAL(10, 2)", "decimal(10,2)", true),
            (SqlBackend::MySql, "DECIMAL(12)", "decimal(12,0)", true),
            (SqlBackend::MySql, "SMALLINT", "smallint(6)", true),
            (SqlBackend::MySql, "SMALLINT", "smallint unsigned", false),
            (SqlBackend::MySql, "TINYINT", "tinyint(4)", true),
            (SqlBackend::MySql, "TINYINT", "tinyint(1)", false),
            (SqlBackend::MySql, "BOOLEAN", "tinyint(1)", true),
            (SqlBackend::MySql, "YEAR", "year(4)", true),
            (SqlBackend::MySql, "REAL", "double", true),
            (SqlBackend::MySql, "TIME", "time", true),
            (SqlBackend::MySql, "TIME(6)", "time", false),
            (SqlBackend::MySql, "text", "text", true),
            (SqlBackend::MySql, "text", "longtext", true),
            (SqlBackend::MySql, "text", "tinytext", false),
            (SqlBackend::MySql, "text", "varchar(255)", false),
            (SqlBackend::MySql, "JSON", "json", true),
            (SqlBackend::MySql, "JSON", MARIADB_JSON, true),
            (SqlBackend::MySql, "JSON", "longtext", false),
            (SqlBackend::MySql, "LONGTEXT", MARIADB_JSON, true),
            (SqlBackend::MySql, "LONGTEXT", "json", false),
            (SqlBackend::Sqlite, "VARCHAR(64)", "VARCHAR(64)", true),
            (SqlBackend::Sqlite, "DECIMAL(10, 2)", "decimal(10,2)", true),
            (SqlBackend::Sqlite, "VARCHAR(64)", "VARCHAR(65)", false),
            (SqlBackend::Mssql, "DATETIME2(3)", "datetime2(3)", true),
            (SqlBackend::Mssql, "DATETIME2(3)", "datetime2(7)", false),
            (SqlBackend::Mssql, "VARCHAR(64)", "varchar(64)", true),
            (SqlBackend::Mssql, "VARCHAR(64)", "nvarchar(64)", false),
            (SqlBackend::Mssql, "NVARCHAR(MAX)", "nvarchar(max)", true),
            (SqlBackend::Mssql, "NVARCHAR(MAX)", "nvarchar(450)", false),
            (SqlBackend::Mssql, "CHAR", "char(1)", true),
            (SqlBackend::Mssql, "DECIMAL(12)", "decimal(12,0)", true),
            (SqlBackend::Mssql, "DATETIME2", "datetime2(7)", true),
            (SqlBackend::Mssql, "TIME(3)", "time(3)", true),
        ] {
            assert_eq!(
                is_type(backend, declared, read),
                Some(same),
                "{backend:?}: {declared} / {read}"
            );
        }
        assert_eq!(is_type(SqlBackend::Postgres, "TEXT", "text"), None);

        // The type the differ names a field's is the one with its arguments.
        for (field, read, same) in [
            ("a DateTime @db.DateTime2(3)", "datetime2(3)", true),
            ("a DateTime @db.DateTime2(3)", "datetime2(7)", false),
            ("a DateTime @db.DateTime2", "datetime2(7)", true),
            ("a String @db.NVarChar(20)", "nvarchar(20)", true),
            ("a Bytes @db.VarBinary(32)", "varbinary(32)", true),
        ] {
            let schema = schema(field);
            let declared = crate::diff::column_type(&schema.models["T"].fields["a"]);
            let crate::diff::ColumnType::Sql(declared) = declared else {
                panic!("{field}");
            };
            assert_eq!(
                is_type(SqlBackend::Mssql, &declared, read),
                Some(same),
                "{field}: {declared} / {read}"
            );
        }
    }

    /// A `CHECK` is split off whole, and only where it is one.
    #[test]
    fn a_check_is_split_from_a_definition() {
        for (definition, rest, check) in [
            ("int CHECK (`a` > 0)", "int", Some("CHECK (`a` > 0)")),
            (
                r"varchar(9) COMMENT 'it''s CHECK (1)' CHECK (`b` <> 'it\'s')",
                "varchar(9) COMMENT 'it''s CHECK (1)'",
                Some(r"CHECK (`b` <> 'it\'s')"),
            ),
            ("enum('a CHECK (','b')", "enum('a CHECK (','b')", None),
            ("CHECK (1)", "", Some("CHECK (1)")),
        ] {
            assert_eq!(split_check(definition), (rest, check));
        }
        assert_eq!(
            split_options("COLLATE x COMMENT 'c' CHECK (`a` in (1,2))"),
            ["COLLATE x", "COMMENT 'c'", "CHECK (`a` in (1,2))"]
        );
    }

    /// Every `MODIFY` of a column states its `CHECK` again, last.
    #[test]
    fn a_check_is_restated() {
        let up = |source: &str, read: &str, target: &str| {
            let mut source = schema(source);
            let options = "COMMENT 'c' CHECK (`a` > 0)";
            record_column_type(&mut source, "T", "a", read, Some(options));
            let diff = SchemaDiffer::new(schema(target))
                .with_backend(SqlBackend::MySql)
                .with_source(source)
                .diff()
                .unwrap();
            crate::MySqlGenerator.generate(&diff).up
        };
        for (source, read, target, column) in [
            ("a Int", "int(11)", "a Int?", "int(11) COMMENT 'c' NULL"),
            (
                "a Int",
                "int(11)",
                "a BigInt",
                "BIGINT COMMENT 'c' NOT NULL",
            ),
            (
                "a DateTime",
                "datetime",
                "a DateTime @default(now())",
                "datetime COMMENT 'c' NOT NULL DEFAULT CURRENT_TIMESTAMP",
            ),
            (
                "a DateTime @default(now())",
                "datetime",
                "a DateTime",
                "datetime COMMENT 'c' NOT NULL",
            ),
        ] {
            assert_eq!(
                up(source, read, target),
                format!("ALTER TABLE `T` MODIFY COLUMN `a` {column} CHECK (`a` > 0);")
            );
        }
    }

    #[test]
    fn an_enum_type_gets_the_values_it_lacks() {
        for (sql_type, values, widened, other_case) in [
            ("enum('a','b')", &["b"][..], None, &[][..]),
            (
                "enum('a')",
                &["a", "it's", r"x\y"],
                Some(r"enum('a','it''s','x\\y')"),
                &[],
            ),
            ("enum('it''s',',)')", &["it's", ",)"], None, &[]),
            (
                "ENUM('a') COLLATE x",
                &["A", "c"],
                Some("ENUM('a','c') COLLATE x"),
                &["A"],
            ),
        ] {
            let (got, case) = enum_with(sql_type, values).unwrap();
            assert_eq!(got.as_deref(), widened, "{sql_type}");
            assert_eq!(case, other_case, "{sql_type}");
        }
        assert_eq!(enum_with("varchar(9)", &["a"]), None);
    }

    /// A MariaDB statement asks for no default of the server's own, where it
    /// can; MySQL and an older MariaDB get the plain one.
    #[test]
    fn a_required_timestamp_gets_no_default_on_mariadb() {
        for (version, is_set) in [
            ("10.6.28-MariaDB", true),
            ("5.5.5-11.4.2-MariaDB", true),
            ("10.6.5-MariaDB", false),
            ("10.2.44-MariaDB", false),
            ("5.7.44", false),
            ("8.4.3", false),
        ] {
            let mut source = schema("a DateTime @default(now()) @db.Timestamp");
            record_column_type(&mut source, "T", "a", "timestamp", Some(""));
            record_server_version(&mut source, version);
            let diff = SchemaDiffer::new(schema("a DateTime @db.Timestamp"))
                .with_backend(SqlBackend::MySql)
                .with_source(source)
                .diff()
                .unwrap();
            let up = crate::MySqlGenerator.generate(&diff).up;
            let expected = if is_set {
                "SET STATEMENT explicit_defaults_for_timestamp = 1 FOR \
                 ALTER TABLE `T` MODIFY COLUMN `a` timestamp NOT NULL;"
            } else {
                "ALTER TABLE `T` ALTER COLUMN `a` DROP DEFAULT;"
            };
            assert_eq!(up, expected, "{version}");
        }
    }

    /// Every statement on a table with a required `TIMESTAMP` that has no
    /// default is run so, on MariaDB; those on another table are not.
    #[test]
    fn every_statement_on_a_table_with_a_bare_timestamp_is_explicit() {
        let schema = |a: &str, rest: &str| {
            let text = format!(
                "model U {{\n  id Int @id\n  t T[]\n  {rest}\n}}\n\
                 model T {{\n  id Int @id\n  {a}\n  {rest}\n}}\n"
            );
            prax_schema::parse_schema(&text).unwrap()
        };
        let up = |a: &str| {
            let old = "b Int\n  @@index([b], map: \"x\")";
            let new = "z Int?\n  b BigInt\n  @@index([z], map: \"y\")";
            let mut source = schema(a, old);
            record_column_type(&mut source, "T", "a", "timestamp", Some(""));
            record_server_version(&mut source, "10.6.28-MariaDB");
            let new = schema(a, new);
            let diff = SchemaDiffer::new(new)
                .with_backend(SqlBackend::MySql)
                .with_source(source)
                .diff()
                .unwrap();
            crate::MySqlGenerator.generate(&diff).up
        };
        let explicit = "SET STATEMENT explicit_defaults_for_timestamp = 1 FOR ";
        let sql = up("a DateTime @db.Timestamp");
        for statement in sql.split("\n\n") {
            assert_eq!(
                statement.starts_with(explicit),
                statement.contains("`T`"),
                "{statement}"
            );
        }
        assert!(sql.contains(explicit) && sql.contains("`U`"), "{sql}");
        for a in [
            "a DateTime? @db.Timestamp",
            "a DateTime @default(now()) @db.Timestamp",
        ] {
            assert!(!up(a).contains(explicit), "{a}");
        }
    }

    /// So is every statement that makes such a table, or adds the column.
    #[test]
    fn a_new_bare_timestamp_is_explicit() {
        let parse = |text: &str| prax_schema::parse_schema(text).unwrap();
        let up = |source: &str, target: &str| {
            let mut source = parse(source);
            record_server_version(&mut source, "10.6.28-MariaDB");
            let diff = SchemaDiffer::new(parse(target))
                .with_backend(SqlBackend::MySql)
                .with_source(source)
                .diff()
                .unwrap();
            crate::MySqlGenerator.generate(&diff).up
        };
        let explicit = "SET STATEMENT explicit_defaults_for_timestamp = 1 FOR ";
        let other = "model U {\n  id Int @id\n  t T[]\n}\n";
        let table = "model T {\n  id Int @id\n  uId Int\n  \
                     u U @relation(fields: [uId], references: [id])\n";
        let new = format!("{other}{table}  a DateTime @db.Timestamp\n  @@index([uId])\n}}\n");
        let sql = up("", &new);
        let guarded = |sql: &str| {
            let of_table = |s: &&str| s.contains("TABLE `T`") || s.contains("ON `T`");
            let statements: Vec<&str> = sql.split("\n\n").collect();
            let all = statements.iter().filter(|s| of_table(s)).count();
            let explicit = statements.iter().filter(|s| s.starts_with(explicit));
            (explicit.count(), all)
        };
        assert_eq!(guarded(&sql), (3, 3), "{sql}");
        let sql = up(&format!("{other}{table}}}\n"), &new);
        assert_eq!(guarded(&sql), (2, 2), "{sql}");
        let sql = up("", &new.replace("DateTime", "DateTime?"));
        assert_eq!(guarded(&sql), (0, 3), "{sql}");
    }

    /// The index of a foreign key's own is added for one that goes, unless
    /// it is there; what prax cannot do is refused.
    #[test]
    fn a_foreign_key_keeps_an_index() {
        let parse = |rest: &str| {
            let text = format!(
                "model U {{\n  id Int @id\n  t T[]\n}}\n\
                 model T {{\n  {rest}\n  \
                 u U @relation(fields: [uId], references: [id], map: \"f\")\n}}\n"
            );
            prax_schema::parse_schema(&text).unwrap()
        };
        let up = |own: bool, source: &str, target: &str| {
            let mut source = parse(source);
            if own {
                record_foreign_key_index(&mut source, "T", "f");
            }
            record_server_version(&mut source, "8.4.3");
            SchemaDiffer::new(parse(target))
                .with_backend(SqlBackend::MySql)
                .with_source(source)
                .diff()
                .map(|diff| crate::MySqlGenerator.generate(&diff).up)
                .map_err(|e| e.to_string())
        };
        let id = "id Int @id\n  uId Int @map(\"u_id\")\n  d Int";
        let indexed = format!("{id}\n  @@index([uId, d], map: \"x\")");
        assert_eq!(
            up(false, &indexed, id).unwrap(),
            "ALTER TABLE `T` DROP INDEX `x`, ADD INDEX `f` (`u_id`);"
        );
        assert_eq!(up(true, &indexed, id).unwrap(), "DROP INDEX `x` ON `T`;");
        let kept = format!("{indexed}\n  @@index([uId], map: \"y\")");
        assert_eq!(
            up(
                false,
                &indexed,
                &kept.replacen("@@index([uId, d], map: \"x\")", "", 1)
            )
            .unwrap(),
            "ALTER TABLE `T` DROP INDEX `x`, ADD INDEX `y` (`u_id`);"
        );

        // The name of its own index is taken.
        let taken = format!("{id}\n  @@index([d], map: \"f\")");
        let error = up(false, &indexed, &taken).unwrap_err();
        assert!(error.contains("Add `@@index([uId])`"), "{error}");
        // The primary key goes before an index can be added.
        let key =
            |fields: &str| format!("id Int\n  uId Int @map(\"u_id\")\n  d Int\n  @@id([{fields}])");
        let error = up(false, &key("uId, d"), &key("uId, id")).unwrap_err();
        assert!(error.contains("Add `@@index([uId])`"), "{error}");
        assert!(up(true, &key("uId, d"), &key("uId, id")).is_ok());
    }

    /// What a schema of `U` and `T`, whose foreign key `f` is on `u_id`, does
    /// to a MySQL database that has `own` as the index of `f` itself.
    fn foreign_key_migration(
        own: bool,
        source: &str,
        target: &str,
    ) -> Result<crate::MigrationSql, String> {
        let parse = |rest: &str| {
            let text = format!(
                "model U {{\n  id Int @id\n  t T[]\n}}\nmodel T {{\n  id Int @id\n  \
                 uId Int @map(\"u_id\")\n  d Int\n  e Int\n  {rest}\n}}\n"
            );
            prax_schema::parse_schema(&text).unwrap()
        };
        let mut source = parse(source);
        if own {
            record_foreign_key_index(&mut source, "T", "f");
        }
        record_server_version(&mut source, "8.4.3");
        SchemaDiffer::new(parse(target))
            .with_backend(SqlBackend::MySql)
            .with_source(source)
            .diff()
            .map(|diff| crate::MySqlGenerator.generate(&diff))
            .map_err(|e| e.to_string())
    }

    /// Fails with every pair of `cases` that is not equal, each with its name.
    fn assert_all_eq<T: PartialEq + std::fmt::Debug>(cases: Vec<(String, T, T)>) {
        let wrong: Vec<String> = cases
            .into_iter()
            .filter(|(_, found, expected)| found != expected)
            .map(|(case, found, expected)| format!("{case}\n  {found:?}\n  {expected:?}"))
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }

    /// The relation of `T` whose foreign key is `name`.
    fn relation(name: &str) -> String {
        format!("u U @relation(fields: [uId], references: [id], map: \"{name}\")")
    }

    /// Indexes that go and come are one statement: the server drops the one
    /// it made for a foreign key by itself when another can take its place,
    /// and refuses to drop one before its replacement is there.
    #[test]
    fn indexes_are_replaced_in_one_statement() {
        let f = relation("f");
        let mut cases = Vec::new();
        for (source, target, up, down) in [
            (
                "@@index([uId], map: \"uId\")",
                "",
                "DROP INDEX `uId`, ADD INDEX `f` (`u_id`)",
                "DROP INDEX `f`, ADD INDEX `uId` (`u_id`)",
            ),
            (
                "@@index([d], map: \"f\")\n  @@index([uId, d], map: \"old\")",
                "",
                "DROP INDEX `old`, DROP INDEX `f`, ADD INDEX `f` (`u_id`)",
                "DROP INDEX `f`, ADD INDEX `old` (`u_id`, `d`), ADD INDEX `f` (`d`)",
            ),
            (
                "@@index([uId, d], map: \"a\")\n  @@index([d], map: \"b\")",
                "@@index([d, e], map: \"a\")\n  @@index([uId, e], map: \"b\")",
                "DROP INDEX `a`, DROP INDEX `b`, ADD INDEX `a` (`d`, `e`), \
                 ADD INDEX `b` (`u_id`, `e`)",
                "DROP INDEX `a`, DROP INDEX `b`, ADD INDEX `a` (`u_id`, `d`), \
                 ADD INDEX `b` (`d`)",
            ),
        ] {
            let of = |rest: &str| format!("{f}\n  {rest}");
            let sql = foreign_key_migration(false, &of(source), &of(target)).unwrap();
            cases.push((source.into(), sql.up, format!("ALTER TABLE `T` {up};")));
            cases.push((source.into(), sql.down, format!("ALTER TABLE `T` {down};")));
        }
        // With a new type of a column one of them covers, too.
        let sql = foreign_key_migration(
            false,
            &format!("{f}\n  z Int\n  @@index([e], map: \"f\")\n  @@index([uId, z], map: \"old\")"),
            &format!("{f}\n  z String @db.Text"),
        )
        .unwrap();
        let up = "ALTER TABLE `T` DROP INDEX `old`, DROP INDEX `f`, \
             MODIFY COLUMN `z` TEXT NOT NULL, ADD INDEX `f` (`u_id`);";
        cases.push(("a new type".into(), sql.up, up.into()));
        assert_all_eq(cases);
    }

    /// MySQL adds one full-text index in a statement: each has its own.
    #[test]
    fn full_text_indexes_are_added_alone() {
        let text = "s String @db.Text\n  z String @db.Text";
        let sql = foreign_key_migration(
            false,
            &format!("{text}\n  @@index([d], map: \"old\")"),
            &format!(
                "{text}\n  @@index([e], map: \"new\")\n  @@index([s], map: \"s1\", type: \
                 FullText)\n  @@index([z], map: \"z1\", type: FullText)"
            ),
        )
        .unwrap();
        assert_eq!(
            sql.up,
            "ALTER TABLE `T` DROP INDEX `old`, ADD INDEX `new` (`e`);\n\n\
             CREATE FULLTEXT INDEX `s1` ON `T`(`s`);\n\n\
             CREATE FULLTEXT INDEX `z1` ON `T`(`z`);"
        );
    }

    /// Nor does the statement that drops them for a new type of their column
    /// add them again.
    #[test]
    fn full_text_indexes_of_a_changed_column_are_added_alone() {
        let text = "s String @db.Text\n  z String @db.Text";
        let indexes = "@@index([s], map: \"s1\", type: FullText)\n  \
                       @@index([z, s], map: \"z1\", type: FullText)";
        let retyped = "s String @db.LongText\n  z String @db.Text";
        let swapped = "@@index([s, z], map: \"s1\", type: FullText)\n  \
                       @@index([z], map: \"z1\", type: FullText)";
        let mut source = prax_schema::parse_schema(&format!(
            "model T {{\n  id Int @id\n  {text}\n  {indexes}\n}}\n"
        ))
        .unwrap();
        record_column_type(&mut source, "T", "s", "text", Some(""));
        record_server_version(&mut source, "8.4.3");
        let target = format!("model T {{\n  id Int @id\n  {retyped}\n  {swapped}\n}}\n");
        let diff = SchemaDiffer::new(prax_schema::parse_schema(&target).unwrap())
            .with_backend(SqlBackend::MySql)
            .with_source(source)
            .diff()
            .unwrap();
        let up = crate::MySqlGenerator.generate(&diff).up;
        for statement in up.split("\n\n") {
            assert!(statement.matches("FULLTEXT").count() <= 1, "{up}");
        }
        assert_eq!(up.matches("FULLTEXT").count(), 2, "{up}");
    }

    /// The index the server made for a foreign key is the schema's when that
    /// declares one of its name.
    #[test]
    fn a_foreign_keys_own_index_can_be_declared() {
        let f = relation("f");
        let up =
            |target: &str| foreign_key_migration(true, &f, target).map(|sql| (sql.up, sql.down));
        let of = |rest: &str| format!("{f}\n  {rest}");
        let same = "@@index([uId], map: \"f\")";
        let mut cases = Vec::new();
        for (target, statement, down) in [
            (of(same), "", ""),
            (
                of("@@index([uId, d], map: \"f\")"),
                "ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `f` (`u_id`, `d`);",
                "ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `f` (`u_id`);",
            ),
            (
                of("@@index([uId(sort: Desc)], map: \"f\")"),
                "ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `f` (`u_id` DESC);",
                "ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `f` (`u_id`);",
            ),
            // Another takes over: as the server does, but undone by the down.
            (
                of("@@index([uId, d], map: \"x\")"),
                "ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `x` (`u_id`, `d`);",
                "ALTER TABLE `T` DROP INDEX `x`, ADD INDEX `f` (`u_id`);",
            ),
            // Declared, it stays beside the other.
            (
                of(&format!("{same}\n  @@index([uId, d], map: \"x\")")),
                "ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `x` (`u_id`, `d`), \
                 ADD INDEX `f` (`u_id`);",
                "ALTER TABLE `T` DROP INDEX `x`, DROP INDEX `f`, ADD INDEX `f` (`u_id`);",
            ),
            // The foreign key goes: its index does with it, unless declared.
            // Then it is made one the server does not drop later.
            (
                "@@index([uId], map: \"f\")".to_string(),
                "ALTER TABLE `T` DROP FOREIGN KEY `f`;\n\n\
                 ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `f` (`u_id`);",
                "ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `f` (`u_id`);\n\n\
                 ALTER TABLE `T` ADD CONSTRAINT `f` FOREIGN KEY (`u_id`) REFERENCES `U` (`id`);",
            ),
            (
                String::new(),
                "ALTER TABLE `T` DROP FOREIGN KEY `f`;\n\nDROP INDEX `f` ON `T`;",
                "CREATE INDEX `f` ON `T`(`u_id`);\n\n\
                 ALTER TABLE `T` ADD CONSTRAINT `f` FOREIGN KEY (`u_id`) REFERENCES `U` (`id`);",
            ),
        ] {
            let expected = (statement.to_string(), down.to_string());
            cases.push((target.clone(), up(&target).unwrap(), expected));
        }
        assert_all_eq(cases);
    }

    /// It cannot be on other columns while the foreign key needs it.
    #[test]
    fn a_foreign_keys_own_index_is_not_taken() {
        let f = relation("f");
        let up = |target: &str| foreign_key_migration(true, &f, target).map(|sql| sql.up);
        let of = |rest: &str| format!("{f}\n  {rest}");
        let error = up(&of("@@index([d], map: \"f\")")).unwrap_err();
        assert!(error.contains("Add `@@index([uId])`"), "{error}");
        // By one that has another name so far neither.
        let error = foreign_key_migration(
            true,
            &of("s String @db.VarChar(9)\n  @@index([s], map: \"c\")"),
            &of("s String @db.VarChar(9)\n  @@index([s], map: \"f\", type: FullText)"),
        );
        let error = error.map(|sql| sql.up).unwrap_err();
        assert!(error.contains("Add `@@index([uId])`"), "{error}");
    }

    /// Nor can the index the server makes for a new one have the name of
    /// another, of a new table neither.
    #[test]
    fn the_index_of_a_new_foreign_key_needs_its_name() {
        let taken = |rest: &str| format!("{}\n  {rest}", relation("g"));
        let clash = taken("@@index([d], map: \"g\")");
        for source in [relation("f"), String::new()] {
            let error = foreign_key_migration(source.contains("\"f\""), &source, &clash);
            let error = error.unwrap_err();
            assert!(error.contains("Add `@@index([uId])`"), "{error}");
        }
        for rest in [
            "@@index([d], map: \"g\")\n  @@index([uId, e], map: \"x\")",
            "@@index([uId, d], map: \"g\")",
        ] {
            foreign_key_migration(false, "", &taken(rest)).unwrap();
        }
        let create = |rest: &str| {
            let mut source = prax_schema::parse_schema("model U {\n  id Int @id\n}\n").unwrap();
            record_server_version(&mut source, "8.4.3");
            let text = format!(
                "model U {{\n  id Int @id\n  t T[]\n}}\nmodel T {{\n  id Int @id\n  uId Int\n  \
                 d Int\n  {rest}\n}}\n"
            );
            SchemaDiffer::new(prax_schema::parse_schema(&text).unwrap())
                .with_backend(SqlBackend::MySql)
                .with_source(source)
                .diff()
                .map(|_| ())
                .map_err(|e| e.to_string())
        };
        let error = create(&clash).unwrap_err();
        assert!(error.contains("Add `@@index([uId])`"), "{error}");
        create(&relation("g")).unwrap();
        create(&taken("@@index([uId], map: \"g\")")).unwrap();
        // One added before it has an index for both.
        let wide = "u2 U @relation(\"w\", fields: [uId, d], references: [id, x], map: \"a\")";
        let named = relation("g").replace("(fields", "(\"n\", fields");
        let both = |first: &str, second: &str, own: Option<&str>| {
            let parse = |lists: &str, rest: &str| {
                let text = format!(
                    "model U {{\n  id Int @id\n  x Int\n  {lists}\n  @@unique([id, x])\n}}\n\
                     model T {{\n  id Int @id\n  uId Int\n  d Int\n  {rest}\n}}\n"
                );
                prax_schema::parse_schema(&text).unwrap()
            };
            let mut source = parse("", own.unwrap_or_default());
            match own {
                Some("") => {}
                Some(_) => record_foreign_key_index(&mut source, "T", "f"),
                None => source.models.retain(|name, _| name != "T"),
            }
            record_server_version(&mut source, "8.4.3");
            let rest = format!("{first}\n  {second}\n  @@index([d], map: \"g\")");
            SchemaDiffer::new(parse(
                "t T[] @relation(\"w\")\n  n T[] @relation(\"n\")",
                &rest,
            ))
            .with_backend(SqlBackend::MySql)
            .with_source(source)
            .diff()
            .map(|diff| crate::MySqlGenerator.generate(&diff).up)
            .map_err(|e| e.to_string())
        };
        both(wide, &named, Some("")).unwrap();
        // They are added by name, those of a new table as the schema has them.
        let last = wide.replace("\"a\"", "\"z\"");
        assert!(both(&last, &named, Some("")).is_err());
        both(&last, &named, None).unwrap();
        assert!(both(&named, wide, None).is_err());
        // Of two on the same columns, the server keeps the index of the later.
        let same = wide.replace("[uId, d]", "[uId]").replace("[id, x]", "[id]");
        for own in [Some(""), None] {
            assert!(both(&same, &named, own).is_err());
        }
        let third = same.replace("u2", "u3").replace("\"a\"", "\"b\"");
        let three = format!("{wide}\n  {third}");
        both(&three, &named, None).unwrap();
        // A renamed one is added before the others.
        let f = named.replace("\"g\"", "\"f\"").replace("\"n\", ", "");
        assert!(both(wide, &named, Some(&f)).is_err());
    }

    /// An index the server did not make, for it would have dropped it when
    /// the other came, is not made again.
    #[test]
    fn an_index_somebody_made_is_left_alone() {
        let f = relation("f");
        let wide = "@@index([uId, d], map: \"x\")";
        let mut cases = Vec::new();
        for (own, index) in [
            (false, "@@index([uId], map: \"u_id\")"),
            (true, "@@index([uId], map: \"f\")"),
        ] {
            let read = match own {
                true => format!("{f}\n  {wide}"),
                false => format!("{f}\n  {index}\n  {wide}"),
            };
            for (relation, up) in [
                ("", "ALTER TABLE `T` DROP FOREIGN KEY `f`;"),
                (
                    relation("g").as_str(),
                    "ALTER TABLE `T` DROP FOREIGN KEY `f`;\n\nALTER TABLE `T` ADD CONSTRAINT `g` \
                     FOREIGN KEY (`u_id`) REFERENCES `U` (`id`);",
                ),
            ] {
                let target = format!("{relation}\n  {index}\n  {wide}");
                let sql = foreign_key_migration(own, &read, &target).unwrap();
                cases.push((target, sql.up, up.to_string()));
            }
        }
        // A descending one can be beside the server's own.
        let descending = "@@index([uId(sort: Desc), d], map: \"x\")";
        let own = "@@index([uId], map: \"f\")";
        let sql = foreign_key_migration(
            true,
            &format!("{f}\n  {descending}"),
            &format!("{own}\n  {descending}"),
        );
        let up = "ALTER TABLE `T` DROP FOREIGN KEY `f`;\n\n\
                  ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `f` (`u_id`);";
        cases.push(("descending".into(), sql.unwrap().up, up.to_string()));
        assert_all_eq(cases);
    }

    /// Another foreign key, or the primary key, takes over from the server's
    /// own index: what the schema has is made again, before.
    #[test]
    fn a_new_key_takes_over() {
        let f = relation("f");
        let own = "@@index([uId], map: \"f\")";
        let again = "DROP INDEX `f`, ADD INDEX `f` (`u_id`)";
        let up = |target: &str| foreign_key_migration(true, &f, target).unwrap().up;
        let renamed = up(&format!("{}\n  {own}", relation("g")));
        assert!(
            renamed.contains(&format!("ALTER TABLE `T` {again};")),
            "{renamed}"
        );
        // Statements for each primary key of `T` after the old one is gone.
        let key = |own: &str| {
            let parse = |id: &str, rest: &str| {
                let text = format!(
                    "model U {{\n  id Int @id\n  t T[]\n}}\nmodel T {{\n  id Int\n  \
                     uId Int @map(\"u_id\")\n  d Int\n  {f}\n  {rest}\n  @@id([{id}])\n}}\n"
                );
                prax_schema::parse_schema(&text).unwrap()
            };
            let mut source = parse("id", "");
            record_foreign_key_index(&mut source, "T", "f");
            record_server_version(&mut source, "8.4.3");
            let diff = SchemaDiffer::new(parse("uId, d", own))
                .with_backend(SqlBackend::MySql)
                .with_source(source)
                .diff()
                .unwrap();
            let sql = crate::MySqlGenerator.generate(&diff);
            (sql.up, sql.down)
        };
        let expected = |up: &str, down: &str| {
            (
                format!("ALTER TABLE `T` DROP PRIMARY KEY;\n\nALTER TABLE `T` {up};"),
                format!("ALTER TABLE `T` {down};\n\nALTER TABLE `T` ADD PRIMARY KEY (`id`);"),
            )
        };
        assert_all_eq(vec![
            (
                "left out".into(),
                key(""),
                expected(
                    "DROP INDEX `f`, ADD PRIMARY KEY (`u_id`, `d`)",
                    "DROP PRIMARY KEY, ADD INDEX `f` (`u_id`)",
                ),
            ),
            (
                "declared".into(),
                key(own),
                expected(
                    "DROP INDEX `f`, ADD PRIMARY KEY (`u_id`, `d`), ADD INDEX `f` (`u_id`)",
                    "DROP INDEX `f`, DROP PRIMARY KEY, ADD INDEX `f` (`u_id`)",
                ),
            ),
        ]);
    }

    /// Full-text indexes whose names others take go first, and the down adds
    /// each back in a statement of its own.
    #[test]
    fn full_text_indexes_give_up_their_names() {
        let text = |name: &str, column: &str| {
            format!("@@index([{column}], map: \"{name}\", type: FullText)\n  ")
        };
        let plain = |name: &str, column: &str| format!("@@index([{column}], map: \"{name}\")\n  ");
        let columns = "s String @db.VarChar(9)\n  z String @db.VarChar(9)\n  ";
        let mut cases = Vec::new();
        for (source, target, up, down) in [
            (
                text("a", "s") + &text("c", "z"),
                plain("a", "s") + &plain("c", "z"),
                "ALTER TABLE `T` DROP INDEX `a`, DROP INDEX `c`, ADD INDEX `a` (`s`), \
                 ADD INDEX `c` (`z`);",
                "ALTER TABLE `T` DROP INDEX `a`, DROP INDEX `c`, ADD FULLTEXT INDEX `a` (`s`);\n\n\
                 CREATE FULLTEXT INDEX `c` ON `T`(`z`);",
            ),
            (
                text("a", "s"),
                text("z1", "s") + &plain("a", "d"),
                "ALTER TABLE `T` DROP INDEX `a`, ADD INDEX `a` (`d`);\n\n\
                 CREATE FULLTEXT INDEX `z1` ON `T`(`s`);",
                "DROP INDEX `z1` ON `T`;\n\n\
                 ALTER TABLE `T` DROP INDEX `a`, ADD FULLTEXT INDEX `a` (`s`);",
            ),
            // One nobody wants the name of is replaced in one statement.
            (
                text("a", "s"),
                text("z1", "s"),
                "ALTER TABLE `T` DROP INDEX `a`, ADD FULLTEXT INDEX `z1` (`s`);",
                "ALTER TABLE `T` DROP INDEX `z1`, ADD FULLTEXT INDEX `a` (`s`);",
            ),
        ] {
            let of = |rest: &str| format!("{columns}{rest}");
            let sql = foreign_key_migration(false, &of(&source), &of(&target)).unwrap();
            cases.push((
                format!("{source}{target}"),
                (sql.up, sql.down),
                (up.to_string(), down.to_string()),
            ));
        }
        assert_all_eq(cases);
    }

    /// Renamed, the foreign key gets another index from the server.
    #[test]
    fn a_renamed_foreign_key_leaves_no_index() {
        let sql = foreign_key_migration(true, &relation("f"), &relation("g"));
        let sql = sql.unwrap().up;
        let statements: Vec<&str> = sql.split("\n\n").collect();
        assert_eq!(statements.len(), 3, "{sql}");
        assert_eq!(statements[1], "DROP INDEX `f` ON `T`;");
    }

    /// The index of one foreign key may be what another uses.
    #[test]
    fn foreign_keys_share_an_index() {
        let parse = |relations: &str, lists: &str| {
            let text = format!(
                "model U {{\n  id Int @id\n  {lists}\n}}\n\
                 model V {{\n  id Int @id\n  t T[]\n}}\n\
                 model T {{\n  id Int @id\n  uId Int\n  {relations}\n  \
                 v V @relation(fields: [uId], references: [id], map: \"g\")\n}}\n"
            );
            prax_schema::parse_schema(&text).unwrap()
        };
        let mut source = parse(&relation("f"), "t T[]");
        record_foreign_key_index(&mut source, "T", "f");
        record_server_version(&mut source, "8.4.3");
        let diff = SchemaDiffer::new(parse("", ""))
            .with_backend(SqlBackend::MySql)
            .with_source(source)
            .diff()
            .unwrap();
        assert_eq!(
            crate::MySqlGenerator.generate(&diff).up,
            "ALTER TABLE `T` DROP FOREIGN KEY `f`;\n\n\
             ALTER TABLE `T` DROP INDEX `f`, ADD INDEX `g` (`uId`);"
        );
    }

    /// One that changes takes over from the server's own, too.
    #[test]
    fn a_changed_index_takes_over() {
        let f = relation("f");
        let sql = foreign_key_migration(
            true,
            &format!("{f}\n  @@index([d], map: \"x\")"),
            &format!("{f}\n  @@index([uId, d], map: \"x\")"),
        )
        .unwrap();
        assert_eq!(
            (sql.up.as_str(), sql.down.as_str()),
            (
                "ALTER TABLE `T` DROP INDEX `f`, DROP INDEX `x`, ADD INDEX `x` (`u_id`, `d`);",
                "ALTER TABLE `T` DROP INDEX `x`, ADD INDEX `f` (`u_id`), ADD INDEX `x` (`d`);"
            )
        );
    }

    /// Nor does the server drop, unseen, an index the schema has that it
    /// made for an unnamed foreign key: that is named as the column.
    #[test]
    fn an_index_of_an_unnamed_foreign_key_stays() {
        let f = relation("T_ibfk_1");
        let mut cases = Vec::new();
        for name in ["u_id", "u_id_2"] {
            let index = format!("@@index([uId], map: \"{name}\")");
            let sql = foreign_key_migration(
                false,
                &format!("{f}\n  {index}"),
                &format!("{f}\n  {index}\n  @@index([uId, d], map: \"x\")"),
            );
            let up = format!(
                "ALTER TABLE `T` DROP INDEX `{name}`, ADD INDEX `x` (`u_id`, `d`), \
                 ADD INDEX `{name}` (`u_id`);"
            );
            cases.push((name.into(), sql.unwrap().up, up));
        }
        assert_all_eq(cases);
        // One somebody made is not touched.
        let index = "@@index([uId], map: \"mine\")";
        let sql = foreign_key_migration(
            false,
            &format!("{f}\n  {index}"),
            &format!("{f}\n  {index}\n  @@index([uId, d], map: \"x\")"),
        );
        assert_eq!(sql.unwrap().up, "CREATE INDEX `x` ON `T`(`u_id`, `d`);");
    }

    /// The rows there get a date that is none, or the server refuses.
    #[test]
    fn a_required_time_without_a_default_is_warned_about() {
        let warnings = |source: &str, target: &str| {
            let parse = |text: &str| prax_schema::parse_schema(text).unwrap();
            let mut read = parse(source);
            let sql_type = match source.contains("@db.Timestamp") {
                true => "timestamp",
                false => "datetime(3)",
            };
            record_column_type(&mut read, "T", "a", sql_type, Some(""));
            let diff = SchemaDiffer::new(parse(target))
                .with_backend(SqlBackend::MySql)
                .with_source(read)
                .diff()
                .unwrap();
            crate::MySqlGenerator.generate(&diff).warnings
        };
        let table = |field: &str| format!("model T {{\n  id Int @id\n  {field}\n}}\n");
        let mut cases = Vec::new();
        for (field, warned) in [
            ("a DateTime @db.Timestamp(0)", true),
            ("a DateTime @db.Timestamp", true),
            ("a DateTime", true),
            ("a Date", true),
            ("a DateTime? @db.Timestamp(0)", false),
            ("a DateTime @default(now()) @db.Timestamp(0)", false),
            ("a Time", false),
            ("a Int", false),
        ] {
            let found = warnings(&table(""), &table(field));
            cases.push((
                format!("{field}: {found:?}"),
                found.len(),
                usize::from(warned),
            ));
            assert!(found.iter().all(|w| w.contains("0000-00-00")), "{found:?}");
            assert!(warnings("", &table(field)).is_empty(), "{field}");
        }
        // One that was optional: MariaDB fills in the time of the migration.
        for (field, warned) in [("DateTime @db.Timestamp(0)", true), ("DateTime", false)] {
            let optional = field.replacen("DateTime", "DateTime?", 1);
            let found = warnings(
                &table(&format!("a {optional}")),
                &table(&format!("a {field}")),
            );
            let count = found.iter().filter(|w| w.contains("NULL")).count();
            cases.push((format!("{field}: {found:?}"), count, usize::from(warned)));
        }
        assert_all_eq(cases);
    }

    /// A computed column goes before the columns it may read, and one that
    /// may read another before that one.
    #[test]
    fn a_computed_column_is_dropped_first() {
        let table = |fields: &str| {
            let text = format!("model T {{\n  id Int @id\n  {fields}\n}}\n");
            prax_schema::parse_schema(&text).unwrap()
        };
        let mut cases = Vec::new();
        for backend in [SqlBackend::Mssql, SqlBackend::MySql] {
            let mut source = table("a Int\n  x Int\n  b Int\n  y Int");
            for column in ["a", "x", "b", "y"] {
                let options = (!["x", "y"].contains(&column)).then_some("");
                record_column_type(&mut source, "T", column, "int", options);
            }
            let diff = SchemaDiffer::new(table(""))
                .with_backend(backend)
                .with_source(source)
                .diff()
                .unwrap();
            let dropped = diff.alter_models[0].drop_fields.join(" ");
            cases.push((format!("{backend:?}"), dropped, "y x a b".to_string()));
        }
        assert_all_eq(cases);
    }

    /// MySQL before 8.0.13 takes no expression as a default.
    #[test]
    fn an_expression_default_is_refused_on_old_mysql() {
        for (version, field, refused) in [
            ("5.7.44", "a String @db.Text @default(\"x\")", true),
            ("5.7.44", "a String @default(uuid())", true),
            ("5.7.44", "a String @default(\"x\")", false),
            ("8.0.12", "a String @db.Text @default(\"x\")", true),
            ("8.0.13", "a String @db.Text @default(\"x\")", false),
            ("10.6.1-MariaDB", "a String @db.Text @default(\"x\")", false),
        ] {
            let mut source = prax_schema::parse_schema("model U {\n  id Int @id\n}\n").unwrap();
            record_server_version(&mut source, version);
            let diff = SchemaDiffer::new(schema(field))
                .with_backend(SqlBackend::MySql)
                .with_source(source)
                .diff();
            let error = diff.err().map(|e| e.to_string()).unwrap_or_default();
            assert_eq!(
                error.contains("@db.VarChar(n)"),
                refused,
                "{version}: {error}"
            );
        }
    }

    #[test]
    fn a_time_literal_is_compared_as_mysql_completes_it() {
        for (default, sql_type, completed) in [
            (
                "'2020-1-1'",
                "TIMESTAMP WITH TIME ZONE",
                "'2020-01-01 00:00:00'",
            ),
            ("'2020-01-01T10:00'", "DATETIME", "'2020-01-01 10:00:00'"),
            (
                "'2020-01-01 10:00:00.500'",
                "TIMESTAMP(3)",
                "'2020-01-01 10:00:00.5'",
            ),
            ("'10:00'", "TIME", "'10:00:00'"),
            ("'10'", "TIME", "'10'"),
            ("'2020-01-01'", "DATE", "'2020-01-01'"),
            ("'2020-01-01'", "TEXT", "'2020-01-01'"),
            (
                "'2020-01-01 10:00:00Z'",
                "DATETIME",
                "'2020-01-01 10:00:00'",
            ),
            (
                "'2020-01-01T10:00:00.50+02:00'",
                "TIMESTAMP(3)",
                "'2020-01-01 08:00:00.5'",
            ),
            ("b'0101'", "bit(8)", "5"),
            ("b'2'", "bit(8)", "b'2'"),
            ("CURRENT_TIMESTAMP", "DATETIME", "CURRENT_TIMESTAMP"),
        ] {
            let got = canonical_default(SqlBackend::MySql, default.to_string(), sql_type);
            assert_eq!(got, completed, "{sql_type}");
        }
    }

    #[test]
    fn a_time_with_a_zone_is_moved_to_utc() {
        for (default, utc) in [
            ("'2020-01-01T10:00:00Z'", Some("'2020-01-01 10:00:00'")),
            ("'2020-01-01 10:00z'", Some("'2020-01-01 10:00:00'")),
            (
                "'2020-03-01T01:30:00.25+02:00'",
                Some("'2020-02-29 23:30:00.25'"),
            ),
            ("'2021-03-01T01:30:00+0200'", Some("'2021-02-28 23:30:00'")),
            ("'2020-01-01T00:00:00+05'", Some("'2019-12-31 19:00:00'")),
            ("'2019-12-31T23:30:00-01:00'", Some("'2020-01-01 00:30:00'")),
            ("'2020-04-30T23:59:59-00:01'", Some("'2020-05-01 00:00:59'")),
            ("'2020-01-01T10:00:00'", None),
            ("'2020-01-01'", None),
            ("'2020-01-01T10:00:00+é2'", None),
            ("'2020-01-01T10:00:00+2'", None),
            ("CURRENT_TIMESTAMP", None),
        ] {
            let got = mysql_utc_literal(default, "TIMESTAMP WITH TIME ZONE");
            assert_eq!(got.as_deref(), utc, "{default}");
        }
        assert_eq!(mysql_utc_literal("'2020-01-01T10:00:00Z'", "TEXT"), None);
        for (default, utc) in [
            ("'10:00:00Z'", Some("'10:00:00'")),
            ("'01:30+02:00'", Some("'23:30:00'")),
            ("'23:30:00.5-01:00'", Some("'00:30:00.5'")),
            ("'2020-01-01T10:00:00Z'", Some("'10:00:00'")),
            ("'10:00:00'", None),
            ("'-10:00:00'", None),
        ] {
            for sql_type in ["TIME", "TIME(3)"] {
                let got = mysql_utc_literal(default, sql_type);
                assert_eq!(got.as_deref(), utc, "{default}");
            }
        }
        assert_eq!(
            mysql_utc_literal("'2020-01-01T01:00:00+02:00'", "DATE").as_deref(),
            Some("'2019-12-31'")
        );
    }

    /// A column made `JSON` asks for JSON in its own `CHECK`.
    #[test]
    fn a_json_column_with_a_check_asks_for_json() {
        let mut source = schema("a String");
        let options = "CHECK (`a` <> 'x' or `a` = 'y')";
        record_column_type(&mut source, "T", "a", "longtext", Some(options));
        let diff = SchemaDiffer::new(schema("a Json"))
            .with_backend(SqlBackend::MySql)
            .with_source(source)
            .diff()
            .unwrap();
        assert_eq!(
            crate::MySqlGenerator.generate(&diff).up,
            "ALTER TABLE `T` MODIFY COLUMN `a` JSON NOT NULL \
             CHECK (json_valid(`a`) and (`a` <> 'x' or `a` = 'y'));"
        );
    }

    /// The changes SQL Server refuses, by what depends on the column.
    #[test]
    fn mssql_changes_are_told_apart() {
        const KINDS: [&str; 7] = [
            "index",
            "statistics",
            "primary key",
            "foreign key",
            "referencing foreign key",
            "check",
            "expression",
        ];
        for (old, new, nullable, refused) in [
            ("varchar(20)", None, None, [false; 7]),
            ("varchar(20)", Some("VARCHAR(20)"), None, [false; 7]),
            (
                "varchar(20)",
                None,
                Some(true),
                [false, false, true, false, false, false, true],
            ),
            (
                "varchar(20)",
                None,
                Some(false),
                [true, true, false, false, true, false, true],
            ),
            (
                "varchar(20)",
                Some("VARCHAR(40) COLLATE x"),
                None,
                [false, false, false, true, true, false, true],
            ),
            (
                "varchar(20)",
                Some("VARCHAR(10)"),
                None,
                [true, true, true, true, true, false, true],
            ),
            ("varchar(20)", Some("NVARCHAR(20)"), None, [true; 7]),
            ("datetime2(7)", Some("DATETIME2(3)"), None, [true; 7]),
            ("char(10)", Some("CHAR(20)"), None, [true; 7]),
            ("varchar(20)", Some("VARCHAR(MAX)"), None, [true; 7]),
        ] {
            let change = MssqlChange::new(old, new, nullable);
            let got = KINDS.map(|kind| change.is_refused_under(kind));
            assert_eq!(got, refused, "{old} to {new:?}, {nullable:?}");
        }
    }

    /// An index in the way of a change is recreated around it, unless a
    /// foreign key needs it, which is reported.
    #[test]
    fn mssql_recreates_an_index_around_a_change() {
        let index = "\n  @@unique([a], map: \"x\")";
        let field = |n: u32| schema(&format!("a String @db.VarChar({n}){index}"));
        let diff = |referenced: bool| {
            let mut source = schema(&format!("a String{index}"));
            record_column_type(&mut source, "T", "a", "varchar(20)", Some(""));
            if referenced {
                let kind = "referencing foreign key";
                record_column_dependent(&mut source, "T", "a", kind, "f");
            }
            SchemaDiffer::new(field(10))
                .with_backend(SqlBackend::Mssql)
                .with_source(source)
                .diff()
                .unwrap()
        };
        let recreated = diff(false);
        assert!(recreated.warnings.is_empty(), "{:?}", recreated.warnings);
        assert_eq!(recreated.alter_models[0].change_indexes.len(), 1);
        let kept = diff(true);
        assert!(kept.alter_models[0].change_indexes.is_empty());
        assert_eq!(kept.warnings.len(), 1, "{:?}", kept.warnings);
        assert!(kept.warnings[0].contains("referencing foreign key \"f\""));
    }

    /// A `@db.*` type is compared with the column's: the same one is no
    /// change, even of a type introspection has no scalar for; a time
    /// precision of 6 is not taken for the default.
    #[test]
    fn a_native_type_is_compared_with_the_columns() {
        for (source, read, target, same) in [
            ("a String", "varchar(64)", "a String @db.VarChar(64)", true),
            ("a String", "varchar(64)", "a String @db.VarChar(65)", false),
            ("a Time", "time", "a Time @db.Time(6)", false),
            ("a Time", "time(6)", "a Time @db.Time(6)", true),
            ("a Unsupported(\"year\")", "year", "a Int @db.Year", true),
        ] {
            let diff = diff(SqlBackend::MySql, source, read, target);
            assert_eq!(diff.is_empty(), same, "{read} / {target}");
            assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
        }
    }

    /// Without a `@db.*` type any column its scalar can be read from is
    /// accepted. `@db.Text` is a type of its own on MySQL alone.
    #[test]
    fn a_plain_scalar_accepts_any_length() {
        for (backend, read) in [
            (SqlBackend::MySql, "varchar(64)"),
            (SqlBackend::MySql, "text"),
            (SqlBackend::Mssql, "nvarchar(255)"),
        ] {
            for target in ["a String", "a String @db.Text"] {
                let same = diff(backend, "a String", read, target).is_empty();
                let grown = target.contains("db.Text") && read == "varchar(64)";
                assert_eq!(same, !grown, "{read} / {target}");
            }
        }
    }

    /// Only the nullability changes: MySQL's `MODIFY COLUMN` and SQL
    /// Server's `ALTER COLUMN` need the type, which is the column's own,
    /// and MySQL's the default, which it would drop.
    #[test]
    fn a_nullability_change_keeps_the_type_and_the_default() {
        let source = "a String @default(\"x\")";
        let target = "a String? @default(\"x\") @db.VarChar(64)";
        let up = |backend| diff(backend, source, "varchar(64)", target);
        let sql = crate::MySqlGenerator.generate(&up(SqlBackend::MySql));
        assert_eq!(
            sql.up,
            "ALTER TABLE `T` MODIFY COLUMN `a` varchar(64) NULL DEFAULT 'x';"
        );
        assert!(sql.warnings.is_empty(), "{:?}", sql.warnings);
        assert_eq!(
            crate::MssqlGenerator.generate(&up(SqlBackend::Mssql)).up,
            "ALTER TABLE [T] ALTER COLUMN [a] varchar(64) NULL;"
        );
    }

    /// A column given another type keeps the options that type can have.
    #[test]
    fn a_new_type_keeps_the_options_it_can_have() {
        let options = "COLLATE utf8mb4_bin AUTO_INCREMENT ON UPDATE CURRENT_TIMESTAMP \
                       INVISIBLE COMMENT 'it''s AUTO_INCREMENT'";
        let kept = "INVISIBLE COMMENT 'it''s AUTO_INCREMENT'";
        for (created, first) in [
            ("VARCHAR(80)", "COLLATE utf8mb4_bin "),
            ("text", "COLLATE utf8mb4_bin "),
            ("BIGINT", "AUTO_INCREMENT "),
            ("TIMESTAMP(3)", "ON UPDATE CURRENT_TIMESTAMP(3) "),
            ("DATETIME", "ON UPDATE CURRENT_TIMESTAMP "),
            ("JSON", ""),
            ("BLOB", ""),
        ] {
            let sql = retyped(created, options, true);
            assert_eq!(sql, format!("{created} {first}{kept}"));
        }
        assert_eq!(
            retyped("DATETIME", "ON UPDATE CURRENT_TIMESTAMP", false),
            "DATETIME"
        );
    }

    /// Where the server ignores it, an index column's order is no change; a
    /// table that is not there yet is still created with it.
    #[test]
    fn an_order_the_server_ignores_is_no_change() {
        let schema = |table: &str, index: &str| {
            let text = format!("model {table} {{\n  id Int @id\n  a Int\n  {index}\n}}\n");
            prax_schema::parse_schema(&text).unwrap()
        };
        let (ascending, descending) = ("@@index([a, id])", "@@index([a(sort: Desc), id])");
        let mut source = schema("T", ascending);
        let up = |source: &Schema, target: Schema| {
            let diff = SchemaDiffer::new(target)
                .with_backend(SqlBackend::MySql)
                .with_source(source.clone())
                .diff()
                .unwrap();
            crate::MySqlGenerator.generate(&diff).up
        };
        assert!(up(&source, schema("T", descending)).contains("DESC"));
        record_unordered_indexes(&mut source, "T");
        assert_eq!(up(&source, schema("T", descending)), "");
        assert_eq!(up(&source, schema("T", ascending)), "");
        assert!(up(&source, schema("New", descending)).contains("DESC"));
    }

    /// An implicit default is no change to a field without one, but is one
    /// to a field with another; its `ON UPDATE` goes with it.
    #[test]
    fn an_implicit_default_matches_none() {
        let mut source = schema("a DateTime @db.Timestamp @default(now())");
        let options = "ON UPDATE CURRENT_TIMESTAMP COMMENT 'x ON UPDATE y'";
        record_column_type(&mut source, "T", "a", "timestamp", Some(options));
        let up = |source: &Schema, target: &str| {
            let diff = SchemaDiffer::new(schema(target))
                .with_backend(SqlBackend::MySql)
                .with_source(source.clone())
                .diff()
                .unwrap();
            crate::MySqlGenerator.generate(&diff).up
        };
        let none = "a DateTime @db.Timestamp";
        assert!(up(&source, none).contains("DROP DEFAULT"));
        record_implicit_default(&mut source, "T", "a");
        assert_eq!(up(&source, none), "");
        assert_eq!(up(&source, "a DateTime @db.Timestamp @default(now())"), "");
        assert_eq!(
            up(&source, "a DateTime? @db.Timestamp"),
            "ALTER TABLE `T` MODIFY COLUMN `a` timestamp COMMENT 'x ON UPDATE y' NULL;"
        );
        assert!(
            up(&source, "a DateTime? @db.Timestamp @default(now())")
                .contains("timestamp ON UPDATE CURRENT_TIMESTAMP COMMENT")
        );
    }

    /// Without options to state it again, a column's nullability is not
    /// changed, which the SQL says.
    #[test]
    fn a_column_that_cannot_be_restated_is_left_alone() {
        let mut source = schema("a Int");
        record_column_type(&mut source, "T", "a", "int", None);
        let diff = SchemaDiffer::new(schema("a Int?"))
            .with_backend(SqlBackend::MySql)
            .with_source(source)
            .diff()
            .unwrap();
        let sql = crate::MySqlGenerator.generate(&diff).up;
        assert!(sql.starts_with("-- Column `a`"), "{sql}");
    }

    /// `@db.Text` in a key or an index is refused, with what to use instead:
    /// MySQL indexes a `TEXT` only by a prefix. A full-text index takes it.
    #[test]
    fn a_text_key_is_refused_on_mysql() {
        let diff = |backend, text: &str| {
            SchemaDiffer::new(prax_schema::parse_schema(text).unwrap())
                .with_backend(backend)
                .diff()
        };
        for model in [
            "model T {\n  id String @id @db.Text\n}\n",
            "model T {\n  id Int @id\n  a String @unique @db.Text\n}\n",
            "model T {\n  id Int @id\n  a String @db.Text\n  @@index([id, a])\n}\n",
            "model T {\n  id Int @id\n  a String @db.Text\n  @@unique([a])\n}\n",
            "model T {\n  id Int @id\n  a String @db.Text\n  u U @relation(fields: [a], \
             references: [k])\n}\nmodel U {\n  k String @id\n}\n",
        ] {
            let error = diff(SqlBackend::MySql, model).unwrap_err().to_string();
            // Not `@db.VarChar(255)`, which fails on a longer value.
            assert!(error.contains("Remove `@db.Text`"), "{error}");
            assert!(!error.contains("@db.VarChar(255)"), "{error}");
            assert!(diff(SqlBackend::Postgres, model).is_ok(), "{model}");
        }
        let full_text =
            "model T {\n  id Int @id\n  a String @db.Text\n  @@index([a], type: FullText)\n}\n";
        assert!(diff(SqlBackend::MySql, full_text).is_ok());
    }

    /// An enum is text on MySQL and SQL Server: a column becoming one gets
    /// that type, and one that is one does not change.
    #[test]
    fn an_enum_is_text() {
        let schema = |field: &str| {
            let text = format!("enum E {{\n  A\n}}\nmodel T {{\n  id Int @id\n  {field}\n}}\n");
            prax_schema::validate_schema(&text).unwrap()
        };
        let up = |backend, source: &str| {
            let diff = SchemaDiffer::new(schema("a E"))
                .with_backend(backend)
                .with_source(schema(source))
                .diff()
                .unwrap();
            crate::SqlDialect::for_backend(backend)
                .generate_migration(&diff)
                .up
        };
        for backend in [SqlBackend::MySql, SqlBackend::Mssql, SqlBackend::Sqlite] {
            assert_eq!(up(backend, "a String"), "", "{backend:?}");
        }
        assert!(up(SqlBackend::MySql, "a Int").contains("`a` VARCHAR(255) NOT NULL"));
        assert!(up(SqlBackend::Mssql, "a Int").contains("[a] NVARCHAR(MAX) NOT NULL"));
        assert!(up(SqlBackend::Postgres, "a String").contains("\"E\""));
    }
}
