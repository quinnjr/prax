//! Runs statements: dispatch, writes and schema changes.

use std::collections::HashMap;
use std::ops::{Bound, ControlFlow};
use std::sync::Arc;

use sqlparser::ast;
use sqlparser::ast::helpers::stmt_create_table::CreateTableBuilder;

use crate::catalog::{ColumnDef, ColumnDefault, IndexDef, TableDef};
use crate::compile::unsupported;
use crate::compile::{Compiler, Scope, Source, column_type, object_name, parse_expr, plain_table};
use crate::error::{RedbError, RedbResult};
use crate::expr::{Env, Expr};
use crate::select::{Scan, StoredRow};
use crate::store::{Store, StoreMut};
use crate::value::{ColumnType, Value, decode_cell, encode_key_parts, encode_row, prefix_end};

/// What a statement produced.
#[derive(Debug, Default)]
pub(crate) struct Output {
    pub(crate) columns: Arc<[String]>,
    pub(crate) rows: Vec<Vec<Value>>,
    /// Rows written, or rows returned by a query.
    pub(crate) affected: u64,
}

/// Run a `SELECT`, producing at most `max` rows.
pub(crate) fn run_query(
    store: &dyn Store,
    statement: &ast::Statement,
    params: &[Value],
    max: Option<usize>,
) -> RedbResult<Output> {
    let ast::Statement::Query(query) = statement else {
        return unsupported(format!("statement {statement}"));
    };
    let plan = Compiler::new(store, params).query(query, None)?;
    let rows = plan.run(store, None, max)?;
    Ok(Output {
        columns: plan.columns.clone(),
        affected: rows.len() as u64,
        rows,
    })
}

/// Run any statement that writes.
///
/// On error some changes may already have been made: the caller must not
/// commit the transaction.
pub(crate) fn run_write(
    store: &dyn StoreMut,
    statement: &ast::Statement,
    params: &[Value],
) -> RedbResult<Output> {
    let writer = Writer {
        compiler: Compiler::new(store, params),
        store,
    };
    match statement {
        ast::Statement::Insert(insert) => writer.insert(insert),
        ast::Statement::Update(update) => writer.update(update),
        ast::Statement::Delete(delete) => writer.delete(delete),
        ast::Statement::CreateTable(create) => writer.create_table(create),
        ast::Statement::CreateIndex(create) => writer.create_index(create),
        ast::Statement::AlterTable(alter) => writer.alter_table(alter),
        ast::Statement::Drop {
            object_type,
            if_exists,
            names,
            ..
        } => writer.drop_objects(*object_type, *if_exists, names),
        ast::Statement::StartTransaction { .. }
        | ast::Statement::Commit { .. }
        | ast::Statement::Rollback { .. } => {
            unsupported("transaction statements; use `QueryEngine::transaction`")
        }
        other => unsupported(format!("statement {other}")),
    }
}

struct Writer<'a> {
    compiler: Compiler<'a>,
    store: &'a dyn StoreMut,
}

/// A compiled `column = expression` list.
type Assignments = Vec<(usize, Expr)>;

/// What to do when an inserted row collides with an existing one.
enum OnConflict {
    Fail,
    /// Skip the row. The target is `None` for any collision.
    Skip(Option<Vec<usize>>),
    Update {
        target: Vec<usize>,
        assignments: Assignments,
        condition: Option<Expr>,
    },
}

/// A compiled `RETURNING` clause.
struct Returning {
    output: Vec<Expr>,
    result: Output,
}

impl Returning {
    fn add(&mut self, store: &dyn Store, row: &[Value]) -> RedbResult<()> {
        self.result.affected += 1;
        if !self.output.is_empty() {
            let env = Env::new(store, row);
            let row = self.output.iter().map(|e| e.eval(&env));
            self.result.rows.push(row.collect::<RedbResult<_>>()?);
        }
        Ok(())
    }
}

impl Writer<'_> {
    fn returning(
        &self,
        items: Option<&Vec<ast::SelectItem>>,
        scope: &Scope<'_>,
    ) -> RedbResult<Returning> {
        let (columns, output) = match items {
            Some(items) => self.compiler.output(items, scope, &mut None)?,
            None => Default::default(),
        };
        Ok(Returning {
            output,
            result: Output {
                columns: columns.into(),
                ..Output::default()
            },
        })
    }

    fn assignments(
        &self,
        list: &[ast::Assignment],
        table: &TableDef,
        scope: &Scope<'_>,
    ) -> RedbResult<Assignments> {
        list.iter()
            .map(|a| match &a.target {
                ast::AssignmentTarget::ColumnName(name) => Ok((
                    table.require_column(object_name(name)?)?,
                    self.compiler.expr(&a.value, scope)?,
                )),
                ast::AssignmentTarget::Tuple(_) => unsupported(a),
            })
            .collect()
    }

    /// Convert a row to the declared column types and check NOT NULL.
    fn conform(&self, table: &TableDef, row: Vec<Value>) -> RedbResult<Vec<Value>> {
        row.into_iter()
            .zip(&table.columns)
            .enumerate()
            .map(|(i, (value, column))| {
                let value = value.coerce(column.ty).map_err(|e| match e {
                    RedbError::Type(m) => {
                        RedbError::Type(format!("{}.{}: {m}", table.name, column.name))
                    }
                    other => other,
                })?;
                if value.is_null() && (column.not_null || table.primary_key.contains(&i)) {
                    return Err(RedbError::NotNullViolation {
                        table: table.name.clone(),
                        column: column.name.clone(),
                    });
                }
                Ok(value)
            })
            .collect()
    }

    // -- rows and their index entries ---------------------------------------

    /// Find the existing row that `row` collides with, and the columns of
    /// the violated key. `preferred` is checked first.
    fn conflict(
        &self,
        table: &TableDef,
        row: &[Value],
        preferred: Option<&[usize]>,
    ) -> RedbResult<Option<(StoredRow, Vec<usize>)>> {
        let mut keys: Vec<(Option<&IndexDef>, &[usize])> = Vec::new();
        if !table.primary_key.is_empty() {
            keys.push((None, &table.primary_key));
        }
        let unique = table.indexes.iter().filter(|i| i.unique);
        keys.extend(unique.map(|i| (Some(i), i.columns.as_slice())));
        keys.sort_by_key(|(_, columns)| !preferred.is_some_and(|p| same_columns(p, columns)));

        for (index, columns) in keys {
            // NULLs are distinct from each other.
            if columns.iter().any(|c| row[*c].is_null()) {
                continue;
            }
            let key = table.key_of(columns, row);
            let existing = match index {
                None => Some(key),
                Some(index) => self.first_with_prefix(&table.index_table(index), &key)?,
            };
            if let Some(row_key) = existing
                && let Some(data) = self.store.get(&table.row_table(), &row_key)?
            {
                return Ok(Some(((row_key, table.decode(&data)?), columns.to_vec())));
            }
        }
        Ok(None)
    }

    /// Value of the first entry whose key starts with `prefix`.
    fn first_with_prefix(&self, name: &str, prefix: &[u8]) -> RedbResult<Option<Vec<u8>>> {
        let end = prefix_end(prefix);
        let range = (
            Bound::Included(prefix),
            end.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
        );
        let mut found = None;
        self.store.scan(name, range, false, &mut |_, value| {
            found = Some(value.to_vec());
            Ok(ControlFlow::Break(()))
        })?;
        Ok(found)
    }

    fn unique_violation(table: &TableDef, columns: &[usize]) -> RedbError {
        RedbError::UniqueViolation {
            table: table.name.clone(),
            columns: table.column_names(columns),
        }
    }

    /// Store a row that is known not to collide with another one.
    fn put_row(&self, table: &TableDef, key: &[u8], row: &[Value]) -> RedbResult<()> {
        for index in &table.indexes {
            let entry = index_entry(table, index, key, row);
            self.store.put(&table.index_table(index), &entry, key)?;
        }
        self.store.put(&table.row_table(), key, &encode_row(row)?)
    }

    fn remove_row(&self, table: &TableDef, (key, row): &StoredRow) -> RedbResult<()> {
        for index in &table.indexes {
            let entry = index_entry(table, index, key, row);
            self.store.remove(&table.index_table(index), &entry)?;
        }
        self.store.remove(&table.row_table(), key)
    }

    /// Replace rows with their new contents.
    fn replace_rows(
        &self,
        table: &TableDef,
        changes: Vec<(StoredRow, Vec<Value>)>,
        returning: &mut Returning,
    ) -> RedbResult<()> {
        // Take out every row whose keys change before putting any back, so
        // that swapping or shifting unique values does not collide. Compare
        // encoded keys: equal values can have different encodings.
        let keys_change = |old: &[Value], new: &[Value]| {
            let indexed = table.indexes.iter().flat_map(|i| &i.columns);
            table
                .primary_key
                .iter()
                .chain(indexed)
                .any(|c| table.key_of(&[*c], old) != table.key_of(&[*c], new))
        };
        for (old, new) in &changes {
            if keys_change(&old.1, new) {
                self.remove_row(table, old)?;
            }
        }
        for ((key, old), new) in changes {
            if keys_change(&old, &new) {
                if let Some((_, columns)) = self.conflict(table, &new, None)? {
                    return Err(Self::unique_violation(table, &columns));
                }
                let key = if table.primary_key.is_empty() {
                    key
                } else {
                    self.reserve_number(table, &new)?;
                    table.key_of(&table.primary_key, &new)
                };
                self.put_row(table, &key, &new)?;
            } else {
                self.store
                    .put(&table.row_table(), &key, &encode_row(&new)?)?;
            }
            returning.add(self.store, &new)?;
        }
        Ok(())
    }

    /// Keep automatic numbering ahead of explicitly chosen numbers.
    fn reserve_number(&self, table: &TableDef, row: &[Value]) -> RedbResult<()> {
        if let Some(column) = table.auto_column()
            && let Ok(Value::Int(n)) = row[column].clone().coerce(ColumnType::Int)
            && n > table.sequence(self.store)?
        {
            table.set_sequence(self.store, n)?;
        }
        Ok(())
    }

    fn next_number(&self, table: &TableDef) -> RedbResult<i64> {
        let next = table.sequence(self.store)?.checked_add(1).ok_or_else(|| {
            RedbError::Type(format!("table {} has run out of row numbers", table.name))
        })?;
        table.set_sequence(self.store, next)?;
        Ok(next)
    }

    // -- INSERT, UPDATE, DELETE ----------------------------------------------

    fn insert(&self, insert: &ast::Insert) -> RedbResult<Output> {
        let ast::TableObject::TableName(name) = &insert.table else {
            return unsupported(format!("INSERT INTO {}", insert.table));
        };
        if insert.replace_into
            || insert.ignore
            || insert.by_name
            || insert.overwrite
            || !insert.assignments.is_empty()
            || insert.partitioned.is_some()
            || !insert.after_columns.is_empty()
            || insert.overriding.is_some()
            || insert.output.is_some()
            || insert.priority.is_some()
            || insert.insert_alias.is_some()
            || insert.settings.is_some()
            || insert.format_clause.is_some()
            || insert.multi_table_insert_type.is_some()
        {
            return unsupported(insert);
        }
        let table = self.compiler.table(object_name(name)?)?;
        let name = match &insert.table_alias {
            Some(alias) => alias.alias.value.as_str(),
            None => &table.name,
        };

        let columns: Vec<usize> = if insert.source.is_none() {
            Vec::new() // DEFAULT VALUES
        } else if insert.columns.is_empty() {
            (0..table.columns.len()).collect()
        } else {
            insert
                .columns
                .iter()
                .map(|c| table.require_column(object_name(c)?))
                .collect::<RedbResult<_>>()?
        };

        // Columns left out take their default.
        let default_compiler = Compiler::for_defaults(self.store);
        let mut defaults = Vec::new();
        for (i, column) in table.columns.iter().enumerate() {
            if !columns.contains(&i)
                && let Some(default) = &column.default
            {
                let expr = match default {
                    ColumnDefault::Value(cell) => Expr::Const(decode_cell(cell)?),
                    ColumnDefault::Sql(sql) => {
                        default_compiler.expr(&parse_expr(sql)?, &Scope::default())?
                    }
                };
                defaults.push((i, expr));
            }
        }

        let no_row = Env::new(self.store, &[]);
        let inputs: Vec<Vec<Value>> = match insert.source.as_deref() {
            None => vec![Vec::new()],
            Some(query) => match &*query.body {
                ast::SetExpr::Values(_)
                    if query.with.is_some()
                        || query.order_by.is_some()
                        || query.limit_clause.is_some()
                        || query.fetch.is_some() =>
                {
                    return unsupported("clauses after VALUES");
                }
                ast::SetExpr::Values(values) => values
                    .rows
                    .iter()
                    .map(|row| {
                        let cells = row.content.iter().map(|e| self.compiler.constant(e));
                        cells.collect::<RedbResult<Vec<_>>>()
                    })
                    .collect::<RedbResult<_>>()?,
                _ => {
                    let plan = self.compiler.query(query, None)?;
                    plan.run(self.store, None, None)?
                }
            },
        };

        let scope = Scope::of(name, table.clone());
        let mut returning = self.returning(insert.returning.as_ref(), &scope)?;
        let on_conflict = self.on_conflict(insert, &table, name)?;

        for input in inputs {
            if input.len() != columns.len() {
                return Err(RedbError::Syntax(format!(
                    "{} values for {} columns",
                    input.len(),
                    columns.len()
                )));
            }
            let mut row = vec![Value::Null; table.columns.len()];
            for (column, default) in &defaults {
                row[*column] = default.eval(&no_row)?;
            }
            for (column, value) in columns.iter().zip(input) {
                row[*column] = value;
            }
            if let Some(column) = table.auto_column()
                && row[column].is_null()
            {
                row[column] = Value::Int(self.next_number(&table)?);
            }
            let row = self.conform(&table, row)?;

            let preferred = match &on_conflict {
                OnConflict::Skip(Some(target)) | OnConflict::Update { target, .. } => {
                    Some(target.as_slice())
                }
                _ => None,
            };
            if let Some((existing, violated)) = self.conflict(&table, &row, preferred)? {
                let handled = preferred.is_none_or(|p| same_columns(p, &violated));
                match &on_conflict {
                    OnConflict::Skip(_) if handled => {}
                    OnConflict::Update {
                        assignments,
                        condition,
                        ..
                    } if handled => {
                        self.upsert(
                            &table,
                            existing,
                            row,
                            assignments,
                            condition.as_ref(),
                            &mut returning,
                        )?;
                    }
                    _ => return Err(Self::unique_violation(&table, &violated)),
                }
                continue;
            }

            let key = if table.primary_key.is_empty() {
                encode_key_parts([&Value::Int(self.next_number(&table)?)])
            } else {
                self.reserve_number(&table, &row)?;
                table.key_of(&table.primary_key, &row)
            };
            self.put_row(&table, &key, &row)?;
            returning.add(self.store, &row)?;
        }
        Ok(returning.result)
    }

    fn on_conflict(
        &self,
        insert: &ast::Insert,
        table: &Arc<TableDef>,
        name: &str,
    ) -> RedbResult<OnConflict> {
        match &insert.or {
            None => {}
            Some(_) if insert.on.is_some() => {
                return unsupported("INSERT OR with ON CONFLICT");
            }
            Some(ast::SqliteOnConflict::Ignore) => return Ok(OnConflict::Skip(None)),
            Some(other) => return unsupported(format!("INSERT {other}")),
        }
        let clause = match &insert.on {
            None => return Ok(OnConflict::Fail),
            Some(ast::OnInsert::OnConflict(clause)) => clause,
            Some(other) => return unsupported(other),
        };
        let target = match &clause.conflict_target {
            None => None,
            Some(ast::ConflictTarget::Columns {
                columns,
                predicate: None,
            }) => {
                let columns: Vec<usize> = columns
                    .iter()
                    .map(|c| table.require_column(&c.value))
                    .collect::<RedbResult<_>>()?;
                let unique = table.indexes.iter().filter(|i| i.unique);
                let mut keys = unique
                    .map(|i| &i.columns)
                    .chain(std::iter::once(&table.primary_key));
                if !keys.any(|k| same_columns(k, &columns)) {
                    return Err(RedbError::Schema(format!(
                        "ON CONFLICT ({}) matches no primary key or unique index of {}",
                        table.column_names(&columns),
                        table.name
                    )));
                }
                Some(columns)
            }
            Some(other) => return unsupported(format!("ON CONFLICT{other}")),
        };
        match (&clause.action, target) {
            (ast::OnConflictAction::DoNothing, target) => Ok(OnConflict::Skip(target)),
            (ast::OnConflictAction::DoUpdate(_), None) => Err(RedbError::Syntax(
                "ON CONFLICT DO UPDATE needs a conflict target".into(),
            )),
            (ast::OnConflictAction::DoUpdate(update), Some(target)) => {
                let mut scope = Scope::of(name, table.clone());
                scope.sources.push(Source {
                    name: "excluded".into(),
                    table: table.clone(),
                    offset: table.columns.len(),
                    qualified_only: true,
                });
                Ok(OnConflict::Update {
                    target,
                    assignments: self.assignments(&update.assignments, table, &scope)?,
                    condition: update
                        .selection
                        .as_ref()
                        .map(|e| self.compiler.expr(e, &scope))
                        .transpose()?,
                })
            }
        }
    }

    /// Apply `DO UPDATE` to the row an insert collided with.
    fn upsert(
        &self,
        table: &TableDef,
        existing: StoredRow,
        inserted: Vec<Value>,
        assignments: &Assignments,
        condition: Option<&Expr>,
        returning: &mut Returning,
    ) -> RedbResult<()> {
        let both = [existing.1.as_slice(), inserted.as_slice()].concat();
        let env = Env::new(self.store, &both);
        if let Some(condition) = condition
            && !condition.accepts(&env)?
        {
            return Ok(());
        }
        let new = self.assign(table, &existing.1, assignments, &env)?;
        self.replace_rows(table, vec![(existing, new)], returning)
    }

    fn assign(
        &self,
        table: &TableDef,
        old: &[Value],
        assignments: &Assignments,
        env: &Env<'_>,
    ) -> RedbResult<Vec<Value>> {
        let mut new = old.to_vec();
        for (column, expr) in assignments {
            new[*column] = expr.eval(env)?;
        }
        self.conform(table, new)
    }

    fn update(&self, update: &ast::Update) -> RedbResult<Output> {
        if update.from.is_some()
            || update.or.is_some()
            || update.on_cluster.is_some()
            || update.output.is_some()
            || update.settings.is_some()
            || update.limit.is_some()
            || !update.order_by.is_empty()
        {
            return unsupported(update);
        }
        let (table, name) = plain_table(&update.table)?;
        let table = self.compiler.table(table)?;
        let scope = Scope::of(name, table.clone());
        let assignments = self.assignments(&update.assignments, &table, &scope)?;
        let mut returning = self.returning(update.returning.as_ref(), &scope)?;
        let mut changes = Vec::new();
        for old in self.targets(&table, update.selection.as_ref(), &scope)? {
            let env = Env::new(self.store, &old.1);
            let new = self.assign(&table, &old.1, &assignments, &env)?;
            changes.push((old, new));
        }
        self.replace_rows(&table, changes, &mut returning)?;
        Ok(returning.result)
    }

    fn delete(&self, delete: &ast::Delete) -> RedbResult<Output> {
        let (ast::FromTable::WithFromKeyword(from) | ast::FromTable::WithoutKeyword(from)) =
            &delete.from;
        let ([from], None, None, true) = (
            from.as_slice(),
            &delete.using,
            &delete.limit,
            delete.order_by.is_empty()
                && delete.tables.is_empty()
                && delete.on_cluster.is_none()
                && delete.output.is_none()
                && delete.settings.is_none(),
        ) else {
            return unsupported(delete);
        };
        let (table, name) = plain_table(from)?;
        let table = self.compiler.table(table)?;
        let scope = Scope::of(name, table.clone());
        let mut returning = self.returning(delete.returning.as_ref(), &scope)?;
        for old in self.targets(&table, delete.selection.as_ref(), &scope)? {
            self.remove_row(&table, &old)?;
            returning.add(self.store, &old.1)?;
        }
        Ok(returning.result)
    }

    fn targets(
        &self,
        table: &Arc<TableDef>,
        filter: Option<&ast::Expr>,
        scope: &Scope<'_>,
    ) -> RedbResult<Vec<StoredRow>> {
        let filter = filter.map(|e| self.compiler.expr(e, scope)).transpose()?;
        Scan::new(table.clone(), filter).collect(self.store)
    }

    // -- Schema ---------------------------------------------------------------

    fn create_table(&self, create: &ast::CreateTable) -> RedbResult<Output> {
        let name = object_name(&create.name)?;
        if TableDef::find(self.store, name)?.is_some() {
            return if create.if_not_exists {
                Ok(Output::default())
            } else {
                Err(RedbError::Schema(format!("table {name} already exists")))
            };
        }
        // Everything but these clauses changes what the table means.
        let supported = CreateTableBuilder::new(create.name.clone())
            .columns(create.columns.clone())
            .constraints(create.constraints.clone())
            .if_not_exists(create.if_not_exists)
            .sqlite_table_options(create.sqlite_table_options.clone())
            .build();
        if *create != supported {
            return unsupported("CREATE TABLE with clauses besides columns and constraints");
        }
        if create.columns.is_empty() {
            return Err(RedbError::Schema(format!("table {name} has no columns")));
        }

        let mut columns: Vec<ColumnDef> = Vec::new();
        let mut primary_key: Vec<usize> = Vec::new();
        let mut unique: Vec<(Option<String>, Vec<usize>)> = Vec::new();
        for (i, c) in create.columns.iter().enumerate() {
            if columns
                .iter()
                .any(|o| o.name.eq_ignore_ascii_case(&c.name.value))
            {
                return Err(RedbError::Schema(format!("duplicate column {}", c.name)));
            }
            let parsed = self.column_definition(name, c)?;
            if parsed.primary_key {
                primary_key.push(i);
            }
            if parsed.unique {
                unique.push((None, vec![i]));
            }
            columns.push(parsed.column);
        }
        let several_keys = || RedbError::Schema(format!("table {name} has several primary keys"));
        if primary_key.len() > 1 {
            return Err(several_keys());
        }
        let mut def = TableDef::new(name.to_string(), columns, primary_key);

        for constraint in &create.constraints {
            match constraint {
                ast::TableConstraint::PrimaryKey(pk) => {
                    if !def.primary_key.is_empty() {
                        return Err(several_keys());
                    }
                    def.primary_key = index_columns(&def, &pk.columns)?;
                }
                ast::TableConstraint::Unique(u)
                    if u.nulls_distinct == ast::NullsDistinctOption::NotDistinct =>
                {
                    return unsupported("NULLS NOT DISTINCT");
                }
                ast::TableConstraint::Unique(u) => {
                    let name = u.name.as_ref().map(|n| n.value.clone());
                    unique.push((name, index_columns(&def, &u.columns)?));
                }
                ast::TableConstraint::ForeignKey(_) => warn_foreign_key(name),
                other => return unsupported(format!("constraint {other}")),
            }
        }
        for (index_name, columns) in unique {
            let index_name = match index_name {
                Some(n) => n,
                None => {
                    let known = def.indexes.iter().map(|i| &i.columns);
                    if known.chain([&def.primary_key]).any(|k| *k == columns) {
                        continue;
                    }
                    let columns = columns.iter().map(|c| def.columns[*c].name.as_str());
                    let base = format!("{name}_{}_key", columns.collect::<Vec<_>>().join("_"));
                    let mut index_name = base.clone();
                    let mut n = 1;
                    while self.index_exists(&def, &index_name)? {
                        n += 1;
                        index_name = format!("{base}{n}");
                    }
                    index_name
                }
            };
            self.add_index(&mut def, index_name, columns, true)?;
        }
        def.save(self.store)?;
        Ok(Output::default())
    }

    fn column_definition(&self, table: &str, c: &ast::ColumnDef) -> RedbResult<ParsedColumn> {
        let mut parsed = ParsedColumn {
            column: ColumnDef {
                name: c.name.value.clone(),
                ty: column_type(&c.data_type),
                not_null: false,
                default: None,
                fill: None,
            },
            primary_key: false,
            unique: false,
        };
        for option in &c.options {
            match &option.option {
                ast::ColumnOption::Null | ast::ColumnOption::Comment(_) => {}
                ast::ColumnOption::NotNull => parsed.column.not_null = true,
                ast::ColumnOption::Default(e) => {
                    // Reject defaults that could never be evaluated.
                    let compiler = Compiler::for_defaults(self.store);
                    let value = compiler.constant(e)?.coerce(parsed.column.ty)?;
                    let sql = e.to_string();
                    parsed.column.default = Some(match compiler.expr(e, &Scope::default())? {
                        Expr::Const(_) => ColumnDefault::Value(encode_row(&[value])?),
                        // Some string literals do not survive printing.
                        _ if parse_expr(&sql).ok().as_ref() != Some(e) => {
                            return unsupported(format!("the default {sql}"));
                        }
                        _ => ColumnDefault::Sql(sql),
                    });
                }
                ast::ColumnOption::PrimaryKey(_) => parsed.primary_key = true,
                ast::ColumnOption::Unique(u)
                    if u.nulls_distinct == ast::NullsDistinctOption::NotDistinct =>
                {
                    return unsupported("NULLS NOT DISTINCT");
                }
                ast::ColumnOption::Unique(_) => parsed.unique = true,
                ast::ColumnOption::ForeignKey(_) => warn_foreign_key(table),
                // Integer primary keys are always numbered automatically.
                ast::ColumnOption::DialectSpecific(tokens)
                    if tokens.iter().all(|t| {
                        matches!(
                            t.to_string().to_ascii_uppercase().as_str(),
                            "AUTOINCREMENT" | "AUTO_INCREMENT"
                        )
                    }) => {}
                other => return unsupported(format!("column option {other}")),
            }
        }
        Ok(parsed)
    }

    fn create_index(&self, create: &ast::CreateIndex) -> RedbResult<Output> {
        if create.predicate.is_some()
            || !create.include.is_empty()
            || create.nulls_distinct == Some(false)
        {
            return unsupported(create);
        }
        let mut def = TableDef::load(self.store, object_name(&create.table_name)?)?;
        let columns = index_columns(&def, &create.columns)?;
        let Some(name) = &create.name else {
            return unsupported("an index without a name");
        };
        let name = object_name(name)?;
        if create.if_not_exists && self.index_owner(name)?.is_some() {
            return Ok(Output::default());
        }
        self.add_index(&mut def, name.to_string(), columns, create.unique)?;
        def.save(self.store)?;
        Ok(Output::default())
    }

    /// The table an index belongs to, and its position there.
    fn index_owner(&self, name: &str) -> RedbResult<Option<(TableDef, usize)>> {
        for table in TableDef::all(self.store)? {
            let position = table
                .indexes
                .iter()
                .position(|i| i.name.eq_ignore_ascii_case(name));
            if let Some(position) = position {
                return Ok(Some((table, position)));
            }
        }
        Ok(None)
    }

    /// Whether an index of this name exists, saved or in `def`.
    fn index_exists(&self, def: &TableDef, name: &str) -> RedbResult<bool> {
        let mut own = def.indexes.iter();
        Ok(own.any(|i| i.name.eq_ignore_ascii_case(name)) || self.index_owner(name)?.is_some())
    }

    /// Add an index to a definition and fill it from the existing rows.
    fn add_index(
        &self,
        def: &mut TableDef,
        name: String,
        columns: Vec<usize>,
        unique: bool,
    ) -> RedbResult<()> {
        if self.index_exists(def, &name)? {
            return Err(RedbError::Schema(format!("index {name} already exists")));
        }
        let index = IndexDef {
            name,
            columns,
            unique,
        };
        let target = def.index_table(&index);
        for (key, row) in Scan::new(Arc::new(def.clone()), None).collect(self.store)? {
            let has_null = index.columns.iter().any(|c| row[*c].is_null());
            if unique && !has_null {
                let prefix = def.key_of(&index.columns, &row);
                if self.first_with_prefix(&target, &prefix)?.is_some() {
                    return Err(Self::unique_violation(def, &index.columns));
                }
            }
            let entry = index_entry(def, &index, &key, &row);
            self.store.put(&target, &entry, &key)?;
        }
        def.indexes.push(index);
        Ok(())
    }

    fn alter_table(&self, alter: &ast::AlterTable) -> RedbResult<Output> {
        let name = object_name(&alter.name)?;
        let mut def = match TableDef::find(self.store, name)? {
            Some(def) => def,
            None if alter.if_exists => return Ok(Output::default()),
            None => return Err(RedbError::NoSuchTable(name.to_string())),
        };
        for operation in &alter.operations {
            let ast::AlterTableOperation::AddColumn {
                if_not_exists: false,
                column_def,
                column_position: None,
                ..
            } = operation
            else {
                return unsupported(format!("ALTER TABLE {operation}"));
            };
            if def.column(&column_def.name.value).is_some() {
                return Err(RedbError::Schema(format!(
                    "duplicate column {}",
                    column_def.name
                )));
            }
            let parsed = self.column_definition(name, column_def)?;
            if parsed.primary_key || parsed.unique {
                return unsupported(
                    "adding a PRIMARY KEY or UNIQUE column; add the column, then create a unique index",
                );
            }
            let mut column = parsed.column;
            // Existing rows read the default as it is now.
            let fill = match &column.default {
                Some(ColumnDefault::Value(cell)) => decode_cell(cell)?,
                Some(ColumnDefault::Sql(sql)) => Compiler::for_defaults(self.store)
                    .constant(&parse_expr(sql)?)?
                    .coerce(column.ty)?,
                None => Value::Null,
            };
            if column.not_null && fill.is_null() {
                return Err(RedbError::Schema(format!(
                    "cannot add NOT NULL column {} without a default",
                    column.name
                )));
            }
            column.fill = Some(encode_row(&[fill])?);
            def.columns.push(column);
        }
        def.save(self.store)?;
        Ok(Output::default())
    }

    fn drop_objects(
        &self,
        kind: ast::ObjectType,
        if_exists: bool,
        names: &[ast::ObjectName],
    ) -> RedbResult<Output> {
        for name in names {
            let name = object_name(name)?;
            match kind {
                ast::ObjectType::Table => match TableDef::find(self.store, name)? {
                    Some(def) => def.delete(self.store)?,
                    None if if_exists => {}
                    None => return Err(RedbError::NoSuchTable(name.to_string())),
                },
                ast::ObjectType::Index => match self.index_owner(name)? {
                    Some((mut def, position)) => {
                        let index = def.indexes.remove(position);
                        self.store.drop_table(&def.index_table(&index))?;
                        def.save(self.store)?;
                    }
                    None if if_exists => {}
                    None => return Err(RedbError::Schema(format!("no such index: {name}"))),
                },
                other => return unsupported(format!("DROP {other}")),
            }
        }
        Ok(Output::default())
    }
}

struct ParsedColumn {
    column: ColumnDef,
    primary_key: bool,
    unique: bool,
}

/// Create a table from a model's metadata, or add the columns it lacks.
/// Returns whether anything changed.
pub(crate) fn ensure_table(
    store: &dyn StoreMut,
    name: &str,
    columns: &[&str],
    primary_key: &[&str],
) -> RedbResult<bool> {
    let column = |name: &&str| ColumnDef {
        name: (*name).to_string(),
        ty: ColumnType::Any,
        not_null: false,
        default: None,
        fill: None,
    };
    match TableDef::find(store, name)? {
        None => {
            let mut def = TableDef::new(
                name.to_string(),
                columns.iter().map(column).collect(),
                Vec::new(),
            );
            def.primary_key = primary_key
                .iter()
                .map(|c| def.require_column(c))
                .collect::<RedbResult<_>>()?;
            def.save(store)?;
            Ok(true)
        }
        Some(mut def) => {
            let current: HashMap<String, usize> = def
                .primary_key
                .iter()
                .map(|c| (def.columns[*c].name.to_ascii_lowercase(), *c))
                .collect();
            let same_key = current.len() == primary_key.len()
                && primary_key
                    .iter()
                    .all(|c| current.contains_key(&c.to_ascii_lowercase()));
            if !same_key {
                return Err(RedbError::Schema(format!(
                    "table {name} has primary key ({}), the model has ({})",
                    def.column_names(&def.primary_key),
                    primary_key.join(", ")
                )));
            }
            let missing: Vec<ColumnDef> = columns
                .iter()
                .filter(|c| def.column(c).is_none())
                .map(column)
                .collect();
            if missing.is_empty() {
                return Ok(false);
            }
            def.columns.extend(missing);
            def.save(store)?;
            Ok(true)
        }
    }
}

fn index_entry(table: &TableDef, index: &IndexDef, key: &[u8], row: &[Value]) -> Vec<u8> {
    let mut entry = table.key_of(&index.columns, row);
    entry.extend(key);
    entry
}

/// Whether two column lists name the same key, in any order.
fn same_columns(a: &[usize], b: &[usize]) -> bool {
    a.len() == b.len() && a.iter().all(|c| b.contains(c))
}

fn index_columns(table: &TableDef, columns: &[ast::IndexColumn]) -> RedbResult<Vec<usize>> {
    columns
        .iter()
        .map(|c| match &c.column.expr {
            ast::Expr::Identifier(i) => table.require_column(&i.value),
            other => unsupported(format!("an index on the expression {other}")),
        })
        .collect()
}

fn warn_foreign_key(table: &str) {
    tracing::warn!(table, "prax-redb does not enforce foreign keys");
}
