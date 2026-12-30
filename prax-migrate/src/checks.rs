//! CHECK constraints: declared by `@@check`, read back from the database,
//! and compared.

use std::collections::{HashMap, HashSet};

use prax_schema::Schema;
use prax_schema::ast::{
    Attribute, AttributeArg, AttributeValue, Enum, Field, FieldType, Ident, Model, Span,
};
use prax_schema::expr::{BinaryOp, Function, SchemaExpr, SqlExpr};
use prax_schema::parser::escape_prax_string;

use crate::canonical::CanonicalForms;
use crate::dialect::SqlBackend;
use crate::diff::{SchemaDiff, condition_type, field_column_name, pg_identifier, pg_object_name};
use crate::error::{MigrateResult, MigrationError};
use crate::expr::{is_condition, normalized, parse_catalog, with_casts, without_literal_casts};

/// A CHECK constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckDiff {
    /// Constraint name.
    pub name: String,
    /// Its condition.
    pub condition: SqlExpr,
}

/// A CHECK constraint that only changes its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRename {
    /// The constraint as the database has it.
    pub old: CheckDiff,
    /// The constraint as the schema declares it.
    pub new: CheckDiff,
}

/// A CHECK constraint as a database reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckInfo {
    /// Constraint name.
    pub name: String,
    /// Its condition, as PostgreSQL prints it (`pg_get_expr`).
    pub expression: String,
}

/// The `@@check` of `model` (in `schema`) that declares the database's
/// `check`. `None` when no schema can declare it.
#[must_use]
pub fn check_attribute(check: &CheckInfo, model: &Model, schema: &Schema) -> Option<Attribute> {
    let condition = declared_condition(&check.expression, model, schema)?;
    Some(attribute(&check.name, condition))
}

/// The condition `sql`, as PostgreSQL prints it, in the words of `model`
/// (in `schema`). `None` when no schema can declare it.
#[must_use]
pub fn declared_condition(sql: &str, model: &Model, schema: &Schema) -> Option<AttributeValue> {
    let resolve = |expr: &SchemaExpr| expr.resolve(&model.fields, schema).ok();
    declared_expression(sql, model, schema, &resolve).map(Into::into)
}

/// The key `sql` of an index, as PostgreSQL prints it, in the words of
/// `model` (in `schema`). `None` when no schema can declare it.
pub(crate) fn declared_key(sql: &str, model: &Model, schema: &Schema) -> Option<SchemaExpr> {
    let resolve = |expr: &SchemaExpr| expr.resolve_key(&model.fields, schema).ok();
    declared_expression(sql, model, schema, &resolve)
}

/// `key`, of an index of the database, as `model` (of `schema`) declares
/// it. `None` when it uses what the schema no longer has.
pub(crate) fn key_declaration(
    key: &SqlExpr,
    model: &Model,
    schema: &Schema,
) -> Option<Result<SchemaExpr, Misread>> {
    let resolve = |expr: &SchemaExpr| expr.resolve_key(&model.fields, schema).ok();
    written(key, model, schema, &resolve)
}

fn declared_expression(
    sql: &str,
    model: &Model,
    schema: &Schema,
    resolve: &dyn Fn(&SchemaExpr) -> Option<SqlExpr>,
) -> Option<SchemaExpr> {
    let stored = parse_catalog(sql)?;
    let condition = compared(&stored, model, schema)?;
    // PostgreSQL's own casts are all there: without one, an operator is
    // not the one a schema means.
    if condition != normalized(&without_literal_casts(&stored)) {
        return None;
    }
    let expr = Declaration { model, schema }.of(&condition)?;
    // Written, it must be read back, as the same condition: a field may
    // have the name of a keyword, or of a variant.
    if SchemaExpr::parse(&expr.to_string()).as_ref() != Ok(&expr) {
        return None;
    }
    // So must a cast PostgreSQL does not add itself.
    let declared = resolve(&expr)?;
    (compared(&declared, model, schema)? == condition).then_some(expr)
}

/// `condition` on `model` in the form in which two are the same when
/// PostgreSQL stores them as the same: with the casts it adds. `None` when
/// what it adds is not known.
pub(crate) fn compared(condition: &SqlExpr, model: &Model, schema: &Schema) -> Option<SqlExpr> {
    let column = |name: &str| condition_type(column_field(model, name)?, schema);
    Some(normalized(&with_casts(condition, &column)?))
}

fn column_field<'a>(model: &'a Model, column: &str) -> Option<&'a Field> {
    model
        .fields
        .values()
        .find(|f| !f.is_relation() && field_column_name(f) == column)
}

/// The enum values a migration renames: by the enum's database name, the
/// old and new value of each.
pub(crate) type RenamedValues = HashMap<String, Vec<(String, String)>>;

/// `condition` on `model` once the values of its enums are renamed, which
/// PostgreSQL does in the conditions it stores.
pub(crate) fn with_renamed_values(
    condition: &SqlExpr,
    model: &Model,
    schema: &Schema,
    renamed: &RenamedValues,
) -> SqlExpr {
    if renamed.is_empty() {
        return condition.clone();
    }
    Renaming {
        columns: Declaration { model, schema },
        renamed,
    }
    .of(condition, None)
}

struct Renaming<'a> {
    columns: Declaration<'a>,
    renamed: &'a RenamedValues,
}

impl Renaming<'_> {
    /// `expr`, a text being a value of the enum `labels` when it is
    /// compared with one.
    fn of(&self, expr: &SqlExpr, labels: Option<&Enum>) -> SqlExpr {
        let sub = |e: &SqlExpr, labels| Box::new(self.of(e, labels));
        let all = |values: &[SqlExpr], labels| values.iter().map(|v| self.of(v, labels)).collect();
        let enum_of = |e: &SqlExpr| self.columns.enum_of(e);
        match expr {
            SqlExpr::Text(text) => {
                let new = labels
                    .and_then(|e| self.renamed.get(e.database_name()))
                    .and_then(|values| values.iter().find(|(old, _)| old == text))
                    .map_or(text, |(_, new)| new);
                SqlExpr::Text(new.clone())
            }
            SqlExpr::Binary(left, op, right) => {
                let labels = enum_of(left).or_else(|| enum_of(right));
                SqlExpr::Binary(sub(left, labels), *op, sub(right, labels))
            }
            SqlExpr::IsDistinctFrom(left, right) => {
                let labels = enum_of(left).or_else(|| enum_of(right));
                SqlExpr::IsDistinctFrom(sub(left, labels), sub(right, labels))
            }
            SqlExpr::In {
                expr,
                values,
                negated,
            } => {
                let labels = enum_of(expr);
                SqlExpr::In {
                    expr: sub(expr, None),
                    values: all(values, labels),
                    negated: *negated,
                }
            }
            SqlExpr::Coalesce(values) => SqlExpr::Coalesce(all(values, enum_of(expr))),
            SqlExpr::Not(inner) => SqlExpr::Not(sub(inner, None)),
            SqlExpr::IsNull { expr, negated } => SqlExpr::IsNull {
                expr: sub(expr, None),
                negated: *negated,
            },
            SqlExpr::Lower(inner) => SqlExpr::Lower(sub(inner, None)),
            SqlExpr::Cast(inner, to) => SqlExpr::Cast(sub(inner, labels), to.clone()),
            SqlExpr::Column(_) | SqlExpr::Int(_) | SqlExpr::Bool(_) | SqlExpr::Now => expr.clone(),
        }
    }
}

/// What stands for a constraint no schema can declare, so that the differ
/// leaves it alone: its SQL, which no schema's `@@check` has.
#[must_use]
pub fn unmanaged_check_attribute(check: &CheckInfo) -> Attribute {
    attribute(
        &check.name,
        AttributeValue::String(check.expression.clone()),
    )
}

fn attribute(name: &str, condition: AttributeValue) -> Attribute {
    let span = Span::new(0, 0);
    let name = AttributeValue::String(name.to_string());
    Attribute::new(
        Ident::new("check", span),
        vec![
            AttributeArg::positional(condition, span),
            AttributeArg::named(Ident::new("map", span), name, span),
        ],
        span,
    )
}

/// Writing a database's condition as a model declares it.
struct Declaration<'a> {
    model: &'a Model,
    schema: &'a Schema,
}

impl Declaration<'_> {
    fn field(&self, column: &str) -> Option<&Field> {
        column_field(self.model, column)
    }

    fn of(&self, expr: &SqlExpr) -> Option<SchemaExpr> {
        let call = |function, left, right| Some(SchemaExpr::Call(function, vec![left, right]));
        Some(match expr {
            SqlExpr::Column(name) => SchemaExpr::Name(self.field(name)?.name().into()),
            SqlExpr::Text(text) => SchemaExpr::Text(text.clone()),
            SqlExpr::Int(value) => SchemaExpr::Int(*value),
            SqlExpr::Bool(value) => SchemaExpr::Bool(*value),
            SqlExpr::Binary(left, op @ (BinaryOp::Eq | BinaryOp::Ne), right) => {
                if let (Some(a), Some(b)) = (null_test(left, false), null_test(right, false)) {
                    let function = if *op == BinaryOp::Eq {
                        Function::BothOrNeither
                    } else {
                        Function::ExactlyOne
                    };
                    return call(function, self.of(a)?, self.of(b)?);
                }
                if *op == BinaryOp::Eq && is_condition(left) && is_condition(right) {
                    return call(Function::Iff, self.of(left)?, self.of(right)?);
                }
                self.binary(left, *op, right)?
            }
            SqlExpr::Binary(left, op, right) => self.binary(left, *op, right)?,
            SqlExpr::Not(inner) => {
                if let SqlExpr::Binary(left, BinaryOp::And, right) = &**inner
                    && let (Some(a), Some(b)) = (null_test(left, true), null_test(right, true))
                {
                    return call(Function::NotBoth, self.of(a)?, self.of(b)?);
                }
                SchemaExpr::Not(Box::new(self.of(inner)?))
            }
            SqlExpr::IsNull { expr, negated } => SchemaExpr::IsNull {
                expr: Box::new(self.of(expr)?),
                negated: *negated,
            },
            SqlExpr::In {
                expr,
                values,
                negated,
            } => {
                let labels = self.enum_of(expr);
                let values: Option<Vec<_>> = values.iter().map(|v| self.value(v, labels)).collect();
                SchemaExpr::In {
                    expr: Box::new(self.of(expr)?),
                    values: values?,
                    negated: *negated,
                }
            }
            SqlExpr::IsDistinctFrom(left, right) => {
                let (left, right) = self.pair(left, right)?;
                return call(Function::IsDistinctFrom, left, right);
            }
            SqlExpr::Coalesce(values) => {
                let labels = values.iter().find_map(|v| self.enum_of(v));
                let values: Option<Vec<_>> = values.iter().map(|v| self.value(v, labels)).collect();
                SchemaExpr::Call(Function::Coalesce, values?)
            }
            SqlExpr::Lower(inner) => SchemaExpr::Call(Function::Lower, vec![self.of(inner)?]),
            SqlExpr::Now => SchemaExpr::Call(Function::Now, Vec::new()),
            // The one PostgreSQL adds: what it adds is compared after.
            SqlExpr::Cast(inner, _) => self.of(inner)?,
        })
    }

    fn binary(&self, left: &SqlExpr, op: BinaryOp, right: &SqlExpr) -> Option<SchemaExpr> {
        let (left, right) = self.pair(left, right)?;
        Some(SchemaExpr::Binary(Box::new(left), op, Box::new(right)))
    }

    fn pair(&self, left: &SqlExpr, right: &SqlExpr) -> Option<(SchemaExpr, SchemaExpr)> {
        let labels = self.enum_of(left).or_else(|| self.enum_of(right));
        Some((self.value(left, labels)?, self.value(right, labels)?))
    }

    /// `expr`, a text being the variant it is the value of when it is
    /// compared with an enum.
    fn value(&self, expr: &SqlExpr, labels: Option<&Enum>) -> Option<SchemaExpr> {
        match (expr, labels) {
            (SqlExpr::Text(text), Some(labels)) => labels
                .variants
                .iter()
                .find(|v| v.db_value() == text)
                .map(|v| SchemaExpr::Name(v.name().into())),
            _ => self.of(expr),
        }
    }

    fn enum_of(&self, expr: &SqlExpr) -> Option<&Enum> {
        match expr {
            SqlExpr::Column(name) => match &self.field(name)?.field_type {
                FieldType::Enum(name) | FieldType::Model(name) => self.schema.enums.get(name),
                _ => None,
            },
            SqlExpr::Coalesce(values) => values.iter().find_map(|v| self.enum_of(v)),
            SqlExpr::Cast(inner, _) => self.enum_of(inner),
            _ => None,
        }
    }
}

/// What `expr` tests, when it is `IS NULL` (`IS NOT NULL` if `negated`).
fn null_test(expr: &SqlExpr, negated: bool) -> Option<&SqlExpr> {
    match expr {
        SqlExpr::IsNull { expr, negated: own } if *own == negated => Some(expr),
        _ => None,
    }
}

/// The CHECK constraints of a model.
#[derive(Debug, Default)]
pub(crate) struct ModelChecks {
    /// Those a schema declares, named, in its order.
    pub checks: Vec<CheckDiff>,
    /// The conditions, by name, of those the database has and no schema
    /// can declare.
    pub unmanaged: HashMap<String, String>,
}

/// The constraints a database has and no schema can declare, which one the
/// schema declares may still be: PostgreSQL's form of its condition tells.
#[derive(Default)]
pub(crate) struct Unread<'a> {
    pub checks: HashMap<String, String>,
    pub canonical: Option<&'a CanonicalForms>,
}

impl Unread<'_> {
    /// Whether `condition` on `table`, named `name` if it is, is one.
    fn has(&self, table: &str, name: Option<&str>, condition: &SqlExpr) -> bool {
        if self.checks.is_empty() {
            return false;
        }
        let form = SqlBackend::Postgres
            .render_condition(condition)
            .ok()
            .and_then(|sql| self.canonical?.predicate_of(table, &sql));
        form.is_some_and(|form| {
            self.checks
                .iter()
                .any(|(own, sql)| sql.trim() == form.trim() && name.is_none_or(|n| n == own))
        })
    }
}

/// The constraints of `model`. One without `map:` is named as PostgreSQL
/// names it: after its column when it has one, then numbered past the
/// names the others have and those of the `unread`; one that is one of
/// those is left out.
pub(crate) fn declared_checks(
    model: &Model,
    schema: &Schema,
    unread: &Unread<'_>,
) -> MigrateResult<ModelChecks> {
    let mut found = ModelChecks::default();
    let mut unnamed = Vec::new();
    for attr in model.attributes.iter().filter(|a| a.is("check")) {
        let name = attr
            .get_arg("map")
            .and_then(|v| v.as_string())
            .map(pg_identifier);
        let Some(condition) = attr.condition() else {
            let sql = attr.first_arg().and_then(|v| v.as_string());
            let sql = sql.unwrap_or_default().to_string();
            found.unmanaged.extend(name.map(|name| (name, sql)));
            continue;
        };
        let condition = condition.resolve(&model.fields, schema).map_err(|reason| {
            MigrationError::InvalidMigration(format!(
                "@@check({condition}) on model {}: {reason}",
                model.name()
            ))
        })?;
        if unread.has(model.table_name(), name.as_deref(), &condition) {
            continue;
        }
        if name.is_none() {
            unnamed.push(found.checks.len());
        }
        found.checks.push(CheckDiff {
            name: name.unwrap_or_default(),
            condition,
        });
    }
    let mut taken: HashSet<String> = found.checks.iter().map(|c| c.name.clone()).collect();
    taken.extend(unread.checks.keys().cloned());
    for i in unnamed {
        let mut columns = Vec::new();
        columns_of(&found.checks[i].condition, &mut columns);
        columns.sort_unstable();
        columns.dedup();
        let column = match columns.as_slice() {
            [one] => Some(one.as_str()),
            _ => None,
        };
        let mut label = "check".to_string();
        let mut number = 0;
        let name = loop {
            let name = pg_object_name(model.table_name(), column, &label);
            if taken.insert(name.clone()) {
                break name;
            }
            number += 1;
            label = format!("check{number}");
        };
        found.checks[i].name = name;
    }
    Ok(found)
}

/// Whether `condition` uses one of `columns`.
pub(crate) fn uses_column(condition: &SqlExpr, columns: &HashSet<&str>) -> bool {
    let mut used = Vec::new();
    columns_of(condition, &mut used);
    used.iter().any(|c| columns.contains(c.as_str()))
}

pub(crate) fn columns_of(expr: &SqlExpr, columns: &mut Vec<String>) {
    match expr {
        SqlExpr::Column(name) => columns.push(name.clone()),
        SqlExpr::Text(_) | SqlExpr::Int(_) | SqlExpr::Bool(_) | SqlExpr::Now => {}
        SqlExpr::Binary(left, _, right) | SqlExpr::IsDistinctFrom(left, right) => {
            columns_of(left, columns);
            columns_of(right, columns);
        }
        SqlExpr::Not(expr)
        | SqlExpr::IsNull { expr, .. }
        | SqlExpr::In { expr, .. }
        | SqlExpr::Lower(expr)
        | SqlExpr::Cast(expr, _) => columns_of(expr, columns),
        SqlExpr::Coalesce(values) => values.iter().for_each(|v| columns_of(v, columns)),
    }
}

/// Compare the database's constraints (`source`) with the schema's
/// (`target`): those to add, to drop and to rename. A changed condition is
/// a drop and an add. One the schema declares under the name of one no
/// schema can declare is taken to be it, with a warning. One on a column
/// whose type changes (`retyped`) is replaced: PostgreSQL stored it for the
/// old type.
pub(crate) fn pair_checks(
    source: ModelChecks,
    target: ModelChecks,
    retyped: &HashSet<&str>,
    table: &str,
    warnings: &mut Vec<String>,
) -> (Vec<CheckDiff>, Vec<CheckDiff>, Vec<CheckRename>) {
    let mut drops = source.checks;
    let mut adds = target.checks;
    adds.retain(|check| {
        let unmanaged = source.unmanaged.contains_key(&check.name);
        if unmanaged {
            warnings.push(format!(
                "check constraint \"{}\" on \"{table}\" is declared, but the database's has a \
                 condition a prax schema cannot express, so the two are not compared: the \
                 constraint is left as it is",
                check.name
            ));
        }
        !unmanaged
    });
    let same = |a: &CheckDiff, b: &CheckDiff| {
        normalized(&a.condition) == normalized(&b.condition) && !uses_column(&a.condition, retyped)
    };
    adds.retain(|new| {
        let found = drops
            .iter()
            .position(|old| old.name == new.name && same(old, new));
        if let Some(i) = found {
            drops.remove(i);
        }
        found.is_none()
    });
    let mut renames = Vec::new();
    adds.retain(|new| {
        // Not one whose name stays in use, by a constraint that changes.
        let found = drops.iter().position(|old| same(old, new));
        if let Some(i) = found {
            renames.push(CheckRename {
                old: drops.remove(i),
                new: new.clone(),
            });
        }
        found.is_none()
    });
    adds.sort_by(|a, b| a.name.cmp(&b.name));
    drops.sort_by(|a, b| a.name.cmp(&b.name));
    renames.sort_by(|a, b| a.new.name.cmp(&b.new.name));
    (adds, drops, renames)
}

/// Take out of `source` (the database's) the constraints that `model` (of
/// `schema`) cannot declare because of what it calls its fields: they are
/// left alone, with a warning, and keep their names, which are returned. Not
/// one whose name (`map:`) or condition it declares.
pub(crate) fn keep_unsayable_checks(
    source: &mut ModelChecks,
    retyped: &HashSet<&str>,
    (model, schema): (&Model, &Schema),
    warnings: &mut Vec<String>,
) -> MigrateResult<Vec<String>> {
    let declared = declared_checks(model, schema, &Unread::default())?.checks;
    let named: HashSet<String> = model
        .attributes
        .iter()
        .filter(|a| a.is("check"))
        .filter_map(|a| a.get_arg("map")?.as_string().map(pg_identifier))
        .collect();
    let mut kept = Vec::new();
    source.checks.retain(|check| {
        let same = |c: &CheckDiff| normalized(&c.condition) == normalized(&check.condition);
        let unsayable = !uses_column(&check.condition, retyped)
            && !named.contains(&check.name)
            && !declared.iter().any(same)
            && matches!(
                condition_declaration(&check.condition, model, schema),
                Some(Err(Misread))
            );
        if unsayable {
            warnings.push(format!(
                "check constraint \"{}\" on \"{}\" is left as it is: with the names the fields \
                 of model {} have, an @@check of it would mean something else",
                check.name,
                model.table_name(),
                model.name()
            ));
            kept.push(check.name.clone());
        }
        !unsayable
    });
    Ok(kept)
}

/// A condition that, written with a model's names, means something else: an
/// enum's value has the name of a field, or a field that of a keyword.
pub(crate) struct Misread;

/// `condition` as `model` (of `schema`) declares it. `None` when it uses
/// what the schema no longer has.
pub(crate) fn condition_declaration(
    condition: &SqlExpr,
    model: &Model,
    schema: &Schema,
) -> Option<Result<SchemaExpr, Misread>> {
    let resolve = |expr: &SchemaExpr| expr.resolve(&model.fields, schema).ok();
    written(condition, model, schema, &resolve)
}

fn written(
    condition: &SqlExpr,
    model: &Model,
    schema: &Schema,
    resolve: &dyn Fn(&SchemaExpr) -> Option<SqlExpr>,
) -> Option<Result<SchemaExpr, Misread>> {
    let expr = Declaration { model, schema }.of(condition)?;
    let read = SchemaExpr::parse(&expr.to_string()).ok();
    let same = read
        .and_then(|read| resolve(&read))
        .is_some_and(|read| normalized(&read) == normalized(condition));
    Some(if same { Ok(expr) } else { Err(Misread) })
}

/// A warning for each constraint `diff` drops because `target` (the
/// schema) does not declare it, with the attribute that keeps it. Before
/// `@@check`, migrations left them alone.
#[must_use]
pub fn dropped_check_warnings(diff: &SchemaDiff, target: &Schema) -> Vec<String> {
    let mut warnings = Vec::new();
    for alter in &diff.alter_models {
        let model = target
            .models
            .values()
            .find(|m| m.table_name() == alter.table_name);
        for check in &alter.drop_checks {
            if alter.add_checks.iter().any(|c| c.name == check.name) {
                continue;
            }
            let declaration = model
                .and_then(|model| condition_declaration(&check.condition, model, target)?.ok())
                .map(|condition| {
                    format!(
                        ". To keep it, declare `@@check({condition}, map: \"{}\")` on model {}",
                        escape_prax_string(&check.name),
                        alter.name
                    )
                })
                .unwrap_or_default();
            warnings.push(format!(
                "check constraint \"{}\" on \"{}\" is dropped: the schema does not declare \
                 it{declaration}",
                check.name, alter.table_name
            ));
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::SqlBackend;
    use crate::diff::SchemaDiffer;
    use crate::sql::{MigrationSql, PostgresSqlGenerator};

    fn schema(attributes: &str) -> Schema {
        prax_schema::validate_schema(&format!(
            "enum State {{\n  Open\n  Done @map(\"done_state\")\n  @@map(\"state\")\n}}\n\
             model Task {{\n  id Int @id\n  state State\n  title String?\n  \
             doneAt DateTime? @map(\"done_at\")\n  number Int\n  flag Boolean\n  {attributes}\n  \
             @@map(\"tasks\")\n}}\n"
        ))
        .unwrap_or_else(|e| panic!("{attributes}: {e:?}"))
    }

    fn diff(from: &str, to: &str) -> SchemaDiff {
        SchemaDiffer::new(schema(to))
            .with_source(schema(from))
            .with_backend(SqlBackend::Postgres)
            .diff()
            .unwrap()
    }

    fn sql(from: &str, to: &str) -> MigrationSql {
        PostgresSqlGenerator.generate(&diff(from, to))
    }

    const NUMBER: &str = r#"@@check(number >= 1, map: "tasks_number")"#;

    #[test]
    fn a_new_table_has_its_checks() {
        let diff = SchemaDiffer::new(schema(
            r#"@@check(iff(state = Done, doneAt is not null), map: "done")"#,
        ))
        .with_backend(SqlBackend::Postgres)
        .diff()
        .unwrap();
        let up = PostgresSqlGenerator.generate(&diff).up;
        let check =
            r#"CONSTRAINT "done" CHECK (("state" = 'done_state') = ("done_at" IS NOT NULL))"#;
        let table = up.find("CREATE TABLE \"tasks\"").unwrap();
        assert!(up[table..].contains(check), "{up}");
    }

    #[test]
    fn an_added_check_is_undone_by_dropping_it() {
        let sql = sql("", NUMBER);
        assert_eq!(
            sql.up.trim(),
            r#"ALTER TABLE "tasks" ADD CONSTRAINT "tasks_number" CHECK ("number" >= 1);"#
        );
        assert_eq!(
            sql.down.trim(),
            r#"ALTER TABLE "tasks" DROP CONSTRAINT IF EXISTS "tasks_number";"#
        );
    }

    #[test]
    fn a_dropped_check_is_undone_by_adding_it() {
        let (add, drop) = (sql("", NUMBER), sql(NUMBER, ""));
        assert_eq!((drop.up, drop.down), (add.down, add.up));
    }

    #[test]
    fn a_changed_check_is_replaced_and_restored() {
        let sql = sql(NUMBER, r#"@@check(number >= 2, map: "tasks_number")"#);
        for (text, kept) in [(&sql.up, "\"number\" >= 2"), (&sql.down, "\"number\" >= 1")] {
            let drop = text.find("DROP CONSTRAINT IF EXISTS").expect("a drop");
            let add = text.find(kept).expect("an add");
            assert!(drop < add, "{text}");
        }
    }

    #[test]
    fn a_renamed_check_is_renamed() {
        let sql = sql(NUMBER, r#"@@check(number >= 1, map: "positive")"#);
        assert_eq!(
            sql.up.trim(),
            r#"ALTER TABLE "tasks" RENAME CONSTRAINT "tasks_number" TO "positive";"#
        );
        assert_eq!(
            sql.down.trim(),
            r#"ALTER TABLE "tasks" RENAME CONSTRAINT "positive" TO "tasks_number";"#
        );
    }

    /// Named as PostgreSQL names an unnamed one.
    #[test]
    fn unnamed_checks_are_named_after_their_columns() {
        let attributes = "@@check(number >= 1)\n  @@check(number < 9)\n  \
                          @@check(flag or title is null)\n  @@check(number > 0 or number < 5)";
        let names: Vec<String> = diff("", attributes).alter_models[0]
            .add_checks
            .iter()
            .map(|c| c.name.clone())
            .collect();
        assert_eq!(
            names,
            [
                "tasks_check",
                "tasks_number_check",
                "tasks_number_check1",
                "tasks_number_check2"
            ]
        );
    }

    /// One prax does not read back is still the schema's own when
    /// PostgreSQL writes the schema's condition the same: it is not added
    /// again under the next name.
    #[test]
    fn an_unread_check_that_is_the_schemas_own_is_not_added_again() {
        let mut source = schema("");
        let stored = "(number % 1 >= 1)";
        let info = CheckInfo {
            name: "tasks_number_check".to_string(),
            expression: stored.to_string(),
        };
        let key = source.models.keys().next().unwrap().clone();
        let attributes = &mut source.models.get_mut(&key).unwrap().attributes;
        attributes.push(unmanaged_check_attribute(&info));
        let target = schema("@@check(number >= 1)");
        let requests = crate::canonical_requests(&source, &target);
        assert_eq!(requests.len(), 1, "{requests:?}");
        let names = |form: &str| {
            let mut forms = CanonicalForms::new();
            forms.insert(&requests[0], form);
            let diff = SchemaDiffer::new(target.clone())
                .with_source(source.clone())
                .with_canonical_forms(forms)
                .diff()
                .unwrap();
            let added = diff.alter_models.iter().flat_map(|m| &m.add_checks);
            added.map(|c| c.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(names(stored), Vec::<String>::new());
        assert_eq!(names("(number >= 1)"), ["tasks_number_check1"]);
    }

    /// An index whose condition is not read is recreated too when a column
    /// it may use changes type.
    #[test]
    fn an_unread_index_condition_follows_a_type_change() {
        let schema = |kind: &str| {
            prax_schema::validate_schema(&format!(
                "model T {{\n id Int @id\n a {kind}\n b String\n \
                 @@index([id], where: \"a LIKE 'b%'\", map: \"i\")\n \
                 @@index([id], where: \"b LIKE 'a%'\", map: \"j\")\n}}"
            ))
            .unwrap()
        };
        let diff = SchemaDiffer::new(schema("String @db.VarChar(9)"))
            .with_source(schema("String"))
            .diff()
            .unwrap();
        let changed = &diff.alter_models[0].change_indexes;
        assert_eq!(changed.len(), 1, "{changed:?}");
        assert_eq!(changed[0].new.name, "i");
    }

    /// A name PostgreSQL would cut, or that another constraint of the table
    /// has, is an error before the database makes it one.
    #[test]
    fn names_the_database_would_refuse_are_errors() {
        let problems = |attributes: &str| {
            SchemaDiffer::new(schema(attributes))
                .with_backend(SqlBackend::Postgres)
                .diff()
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default()
        };
        let long = format!("@@check(number > 0, map: \"{}\")", "n".repeat(64));
        assert!(problems(&long).contains("64 bytes"));
        let clash = "@@check(number > 0, map: \"n\")\n  @@unique([number], map: \"n\")";
        assert!(problems(clash).contains("\"n\""), "{}", problems(clash));
        let index = "@@check(number > 0, map: \"n\")\n  @@index([number], map: \"n\")";
        assert_eq!(problems(index), "");
    }

    /// Another spelling of a condition is not a change, nor the order the
    /// constraints are declared in.
    #[test]
    fn equal_checks_make_no_migration() {
        let other = r#"@@check(flag and number > 0, map: "f")"#;
        for (from, to) in [
            (format!("{NUMBER}\n{other}"), format!("{other}\n{NUMBER}")),
            (
                r#"@@check(state in [Open], map: "s")"#.to_string(),
                r#"@@check(state = Open, map: "s")"#.to_string(),
            ),
        ] {
            assert!(diff(&from, &to).is_empty(), "{from} / {to}");
        }
    }

    #[test]
    fn a_check_is_dropped_before_its_column_and_added_after_it() {
        let source = prax_schema::validate_schema(
            "model T {\n id Int @id\n a Int\n @@check(a > 0, map: \"a\")\n}",
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            "model T {\n id Int @id\n b Int?\n @@check(b > 0, map: \"b\")\n}",
        )
        .unwrap();
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        let up = PostgresSqlGenerator.generate(&diff).up;
        let at = |text: &str| up.find(text).unwrap_or_else(|| panic!("{text}: {up}"));
        assert!(at("DROP CONSTRAINT IF EXISTS \"a\"") < at("DROP COLUMN IF EXISTS \"a\""));
        assert!(at("ADD COLUMN \"b\"") < at("ADD CONSTRAINT \"b\""));
    }

    #[test]
    fn a_database_without_support_is_an_error() {
        for backend in [
            SqlBackend::MySql,
            SqlBackend::Sqlite,
            SqlBackend::Mssql,
            SqlBackend::DuckDb,
        ] {
            let error = SchemaDiffer::new(schema(NUMBER))
                .with_backend(backend)
                .diff()
                .unwrap_err()
                .to_string();
            assert!(error.contains("@@check"), "{error}");
        }
    }

    fn info(expression: &str) -> CheckInfo {
        CheckInfo {
            name: "c".into(),
            expression: expression.into(),
        }
    }

    fn condition_declaration(expression: &str) -> Option<String> {
        let schema = schema("");
        let attr = check_attribute(&info(expression), &schema.models["Task"], &schema)?;
        assert_eq!(attr.get_arg("map").unwrap().as_string(), Some("c"));
        attr.condition().map(|c| c.to_string())
    }

    #[test]
    fn a_database_check_is_declared_in_the_schemas_words() {
        for (stored, declared) in [
            ("(number >= 1)", "number >= 1"),
            (
                "(state = ANY (ARRAY['Open'::state, 'done_state'::state]))",
                "state in [Open, Done]",
            ),
            ("(state <> 'done_state'::state)", "state <> Done"),
            (
                "((title IS NULL) = (done_at IS NULL))",
                "both_or_neither(title, doneAt)",
            ),
            (
                "((title IS NULL) <> (done_at IS NULL))",
                "exactly_one(title, doneAt)",
            ),
            (
                "(NOT ((title IS NOT NULL) AND (done_at IS NOT NULL)))",
                "not_both(title, doneAt)",
            ),
            (
                "((state = 'done_state'::state) = (done_at IS NOT NULL))",
                "iff(state = Done, doneAt is not null)",
            ),
            ("(title = 'Open'::text)", "title = \"Open\""),
            ("(flag = true)", "flag = true"),
            ("flag", "flag"),
        ] {
            assert_eq!(
                condition_declaration(stored).as_deref(),
                Some(declared),
                "{stored}"
            );
        }
    }

    #[test]
    fn a_check_no_schema_can_declare_has_no_declaration() {
        for stored in [
            "(title ~~ 'a%'::text)",
            "(missing IS NULL)",
            "(state = 'Unknown'::state)",
            "(title = 1)",
        ] {
            assert_eq!(condition_declaration(stored), None, "{stored}");
        }
    }

    #[test]
    fn an_unmanaged_check_is_left_alone() {
        let mut source = schema("");
        source.models["Task"]
            .attributes
            .push(unmanaged_check_attribute(&info("(title ~~ 'a%'::text)")));
        for target in ["", r#"@@check(number >= 1, map: "c")"#] {
            let diff = SchemaDiffer::new(schema(target))
                .with_source(source.clone())
                .diff()
                .unwrap();
            assert!(diff.is_empty(), "{target}");
        }
    }

    #[test]
    fn a_dropped_check_is_warned_about_with_its_declaration() {
        let found = dropped_check_warnings(&diff(NUMBER, ""), &schema(""));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("\"tasks_number\" on \"tasks\""),
            "{found:?}"
        );
        assert!(found[0].contains(NUMBER), "{found:?}");
        // Replaced under its name: nothing is lost unnoticed.
        let changed = r#"@@check(number >= 2, map: "tasks_number")"#;
        assert!(dropped_check_warnings(&diff(NUMBER, changed), &schema(changed)).is_empty());
    }

    #[test]
    fn a_typed_index_condition_equals_its_stored_form() {
        let typed = r#"@@index([number], where: state in [Open, Done], map: "i")"#;
        let stored = r#"@@index([number], where: "(state = ANY (ARRAY['Open'::state, 'done_state'::state]))", map: "i")"#;
        assert!(diff(stored, typed).is_empty());
        assert!(
            !diff(
                stored,
                r#"@@index([number], where: state = Open, map: "i")"#
            )
            .is_empty()
        );
        let up = sql("", typed).up;
        assert!(
            up.contains(r#"WHERE "state" IN ('Open', 'done_state');"#),
            "{up}"
        );
    }
}
