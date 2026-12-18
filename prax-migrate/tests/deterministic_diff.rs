//! The differ and the PostgreSQL generator emit the same migration, byte
//! for byte, every run over the same input: no `HashMap` iteration order
//! leaks into the statements, their order, or the warnings.

use prax_migrate::SchemaDiffer;
use prax_migrate::sql::PostgresSqlGenerator;

/// `count` models, each with defaults, an enum column, an index, a
/// compound unique and (but the first) a relation to the one before.
/// `variant` changes some of them, as a later version of the schema would.
fn schema(count: usize, variant: bool) -> String {
    let mut text = String::new();
    let values = if variant { "a b c" } else { "a b z" };
    text.push_str(&format!("enum Status {{ {values} }}\n\n"));
    for e in 0..8 {
        let extra = if variant { " w" } else { "" };
        text.push_str(&format!("enum Kind{e} {{ p q r{extra} }}\n\n"));
    }
    for i in 0..count {
        text.push_str(&format!("model M{i} {{\n  id Int @id @auto\n"));
        let default = if variant { "new" } else { "old" };
        text.push_str(&format!("  name String @default(\"{default}{i}\")\n"));
        if variant {
            text.push_str(&format!("  count Int @default({i})\n"));
            text.push_str("  added String @default(\"x\")\n");
        } else {
            text.push_str("  old String @default(\"gone\")\n");
            text.push_str(&format!("  count Int @default({})\n", i + 1));
        }
        text.push_str("  createdAt DateTime @default(now())\n");
        text.push_str("  status Status @default(a)\n");
        text.push_str(&format!("  kind Kind{} @default(p)\n", i % 8));
        if i > 0 {
            text.push_str("  parentId Int?\n");
            text.push_str(&format!(
                "  parent M{}? @relation(fields: [parentId], references: [id])\n",
                i - 1
            ));
        }
        if variant {
            text.push_str("  @@index([name, count])\n");
        } else {
            text.push_str("  @@index([name])\n  @@index([old])\n");
        }
        text.push_str("  @@unique([name, createdAt])\n}\n\n");
    }
    if !variant {
        for i in 0..12 {
            text.push_str(&format!(
                "model Dropped{i} {{\n  id Int @id @auto\n  note String @default(\"n\")\n  \
                 @@index([note])\n}}\n\n"
            ));
        }
    }
    text
}

/// The migration from `source` (or an empty database) to `target`, as the
/// text a run writes: every statement, both directions, and every warning.
fn migration(source: Option<&str>, target: &str) -> String {
    let target = prax_schema::validate_schema(target).expect("target validates");
    let mut differ = SchemaDiffer::new(target);
    if let Some(source) = source {
        differ = differ.with_source(prax_schema::validate_schema(source).expect("source"));
    }
    let diff = differ.diff().expect("diff");
    let sql = PostgresSqlGenerator.generate(&diff);
    format!(
        "{}\n--down--\n{}\n--warnings--\n{}\n{}\n--irreversible--\n{}\n--summary--\n{}",
        sql.up,
        sql.down,
        diff.warnings.join("\n"),
        sql.warnings.join("\n"),
        sql.irreversible.join("\n"),
        diff.summary(),
    )
}

/// Panic unless `run` is `first`, showing where they part.
#[track_caller]
fn assert_same(first: &str, run: &str) {
    if first == run {
        return;
    }
    let (a, b): (Vec<&str>, Vec<&str>) = (first.lines().collect(), run.lines().collect());
    let at = a
        .iter()
        .zip(&b)
        .position(|(x, y)| x != y)
        .unwrap_or(a.len().min(b.len()));
    let from = at.saturating_sub(3);
    panic!(
        "the runs differ at line {at}:\n--- first ---\n{}\n--- this run ---\n{}",
        a[from..(at + 3).min(a.len())].join("\n"),
        b[from..(at + 3).min(b.len())].join("\n"),
    );
}

/// Creating 40 tables from an empty database: the same text every run.
#[test]
fn a_migration_from_empty_is_the_same_every_run() {
    let target = schema(40, true);
    let first = migration(None, &target);
    assert!(first.contains("CREATE TABLE \"M39\""), "{first}");
    for _ in 0..30 {
        assert_same(&first, &migration(None, &target));
    }
}

/// Creating, dropping and altering tables, columns, defaults, indexes and
/// enums against an existing database: the same text every run.
#[test]
fn a_migration_between_schemas_is_the_same_every_run() {
    let source = schema(30, false);
    let target = schema(40, true);
    let first = migration(Some(&source), &target);
    assert!(first.contains("DROP TABLE"), "{first}");
    assert!(first.contains("\"added\""), "{first}");
    for _ in 0..30 {
        assert_same(&first, &migration(Some(&source), &target));
    }
}
