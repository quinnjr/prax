use prax_schema::expr::{SchemaExpr, SqlExpr};

use super::{normalized, parse_catalog};
use crate::checks::{compared, declared_condition};
use crate::dialect::SqlBackend;

const SCHEMA: &str = r#"
enum State {
    Draft
    Open
    Closed
}
model T {
    id       Int       @id
    number   Int
    state    State
    kind     String    @db.VarChar(20)
    source   String?
    sourceId String?   @map("source_id")
    at       DateTime?
    failedAt DateTime? @map("failed_at")
    flag     Boolean
}
"#;

fn resolve(text: &str) -> SqlExpr {
    let schema = prax_schema::validate_schema(SCHEMA).unwrap();
    SchemaExpr::parse(text)
        .unwrap()
        .resolve(&schema.models["T"].fields, &schema)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// `condition` as it is compared.
fn as_compared(condition: &SqlExpr) -> SqlExpr {
    let schema = prax_schema::validate_schema(SCHEMA).unwrap();
    compared(condition, &schema.models["T"], &schema)
        .unwrap_or_else(|| panic!("{condition:?}: not compared"))
}

/// The conditions condukt's schema has, and others the language allows, as
/// PostgreSQL 16 writes them back.
const POSTGRES: &[(&str, &str)] = &[
    ("number >= 1", "(number >= 1)"),
    ("number > -1", "(number > '-1'::integer)"),
    ("number + 1 > 2", "((number + 1) > 2)"),
    (
        "exactly_one(source, sourceId)",
        "((source IS NULL) <> (source_id IS NULL))",
    ),
    (
        "both_or_neither(source, sourceId)",
        "((source IS NULL) = (source_id IS NULL))",
    ),
    (
        "not_both(source, sourceId)",
        "(NOT ((source IS NOT NULL) AND (source_id IS NOT NULL)))",
    ),
    (
        "iff(state = Closed, source is not null and at is not null)",
        "((state = 'Closed'::\"State\") = ((source IS NOT NULL) AND (at IS NOT NULL)))",
    ),
    (
        "source is null or sourceId is not null",
        "((source IS NULL) OR (source_id IS NOT NULL))",
    ),
    ("kind <> source", "((kind)::text <> source)"),
    (
        "state in [Draft, Open]",
        "(state = ANY (ARRAY['Draft'::\"State\", 'Open'::\"State\"]))",
    ),
    (
        "state not in [Draft, Open]",
        "(state <> ALL (ARRAY['Draft'::\"State\", 'Open'::\"State\"]))",
    ),
    ("state in [Draft]", "(state = 'Draft'::\"State\")"),
    ("state not in [Draft]", "(state <> 'Draft'::\"State\")"),
    (
        "state in [Draft, Open] or source is null",
        "((state = ANY (ARRAY['Draft'::\"State\", 'Open'::\"State\"])) OR (source IS NULL))",
    ),
    (
        "kind in [\"a\", \"it's\"]",
        "((kind)::text = ANY ((ARRAY['a'::character varying, 'it''s'::character varying])::text[]))",
    ),
    ("kind = \"a\"", "((kind)::text = 'a'::text)"),
    ("flag", "flag"),
    ("flag = true", "(flag = true)"),
    ("not flag", "(NOT flag)"),
    (
        "number = 1 and flag and at is null",
        "((number = 1) AND flag AND (at IS NULL))",
    ),
    (
        "number = 1 and (flag and at is null)",
        "((number = 1) AND flag AND (at IS NULL))",
    ),
    ("at < now()", "(at < now())"),
    (
        "coalesce(at, failedAt) is not null",
        "(COALESCE(at, failed_at) IS NOT NULL)",
    ),
    ("lower(kind) = kind", "(lower((kind)::text) = (kind)::text)"),
    ("lower(kind) = \"x\"", "(lower((kind)::text) = 'x'::text)"),
    (
        "is_distinct_from(source, kind)",
        "(source IS DISTINCT FROM (kind)::text)",
    ),
];

#[test]
fn postgres_conditions_read_back_as_declared() {
    for (declared, stored) in POSTGRES {
        let read = parse_catalog(stored).unwrap_or_else(|| panic!("{stored}: not read"));
        assert_eq!(
            as_compared(&read),
            as_compared(&resolve(declared)),
            "{declared}"
        );
    }
}

/// What prax writes, prax reads.
#[test]
fn postgres_rendering_reads_back_as_declared() {
    for (declared, _) in POSTGRES {
        let declared = resolve(declared);
        let sql = SqlBackend::Postgres.render_condition(&declared).unwrap();
        let read = parse_catalog(&sql).unwrap_or_else(|| panic!("{sql}: not read"));
        assert_eq!(as_compared(&read), as_compared(&declared), "{sql}");
    }
}

#[test]
fn different_conditions_stay_different() {
    let conditions = [
        "number >= 1",
        "number > 1",
        "number - 1 - 1 > 0",
        "number - (1 - 1) > 0",
        "not_both(source, sourceId)",
        "source is null or sourceId is null",
        "flag",
        "flag = true",
        "kind = \"1\"",
        "number = 1",
        "state in [Draft, Open]",
        "state in [Open, Draft]",
        "flag and source is null or at is null",
        "flag and (source is null or at is null)",
    ];
    for (i, a) in conditions.iter().enumerate() {
        for b in &conditions[i + 1..] {
            assert_ne!(
                normalized(&resolve(a)),
                normalized(&resolve(b)),
                "{a} / {b}"
            );
        }
    }
}

/// Reading less than the whole condition would make two different ones
/// equal.
#[test]
fn what_a_schema_cannot_declare_is_not_read() {
    for stored in [
        "(kind ~~ 'a%'::text)",
        "(kind ~ '^a'::text)",
        "(char_length(kind) > 1)",
        "((number)::numeric > 0.5)",
        "((number * 2) > 1)",
        "(flag IS TRUE)",
        "(at > (now() - '1 day'::interval))",
        "(number = ANY (ids))",
        "(kind = 'a'::text COLLATE \"C\")",
        "(kind = E'a\\\\b'::text)",
        "((number > 1) garbage",
        "number > 1)",
        "",
    ] {
        assert_eq!(parse_catalog(stored), None, "{stored}");
    }
}

#[test]
fn deep_catalog_conditions_are_not_read() {
    let text = "(".repeat(100_000) + "flag" + &")".repeat(100_000);
    assert_eq!(parse_catalog(&text), None);
    let text = "flag AND ".repeat(100_000) + "flag";
    assert_eq!(parse_catalog(&text), None);
}

#[test]
fn quoted_columns_keep_their_names() {
    assert_eq!(
        parse_catalog("(\"we\"\"ird Name\" IS NULL)"),
        Some(SqlExpr::IsNull {
            expr: Box::new(SqlExpr::Column("we\"ird Name".into())),
            negated: false,
        })
    );
}

#[test]
fn each_database_gets_its_own_sql() {
    use SqlBackend::*;
    for (declared, flavor, sql) in [
        ("kind = \"it's\"", Postgres, r#""kind" = 'it''s'"#),
        ("kind = \"a\\\\b\"", MySql, r"`kind` = 'a\\b'"),
        ("kind = \"it's\"", Mssql, "[kind] = N'it''s'"),
        ("flag", Postgres, r#""flag""#),
        ("flag", MySql, "`flag`"),
        ("flag", Mssql, "[flag] = 1"),
        ("not flag", Mssql, "NOT ([flag] = 1)"),
        ("flag = false", Postgres, r#""flag" = FALSE"#),
        ("flag = false", Sqlite, r#""flag" = 0"#),
        ("flag = false", Mssql, "[flag] = 0"),
        (
            "both_or_neither(source, sourceId)",
            Sqlite,
            r#"("source" IS NULL) = ("source_id" IS NULL)"#,
        ),
        // T-SQL has no boolean values; the second WHEN keeps "unknown" null.
        (
            "iff(flag, number > 1)",
            Mssql,
            "[flag] = CASE WHEN [number] > 1 THEN 1 WHEN NOT ([number] > 1) THEN 0 END",
        ),
        (
            "state in [Draft, Open]",
            MySql,
            "`state` IN ('Draft', 'Open')",
        ),
        ("number not in [1, 2]", DuckDb, r#""number" NOT IN (1, 2)"#),
        (
            "is_distinct_from(source, kind)",
            MySql,
            "NOT (`source` <=> `kind`)",
        ),
        (
            "is_distinct_from(source, kind)",
            Sqlite,
            r#""source" IS NOT "kind""#,
        ),
        (
            "is_distinct_from(source, kind)",
            Mssql,
            "[source] IS DISTINCT FROM [kind]",
        ),
        ("at < now()", Mssql, "[at] < SYSUTCDATETIME()"),
        (
            "number - (number + 1) > 0",
            Postgres,
            r#"("number" - ("number" + 1)) > 0"#,
        ),
    ] {
        assert_eq!(
            flavor.render_condition(&resolve(declared)).as_deref(),
            Ok(sql),
            "{flavor:?} {declared}"
        );
    }
}

#[test]
fn now_is_refused_where_a_constraint_cannot_call_it() {
    for flavor in [SqlBackend::MySql, SqlBackend::Sqlite] {
        let error = flavor.render_condition(&resolve("at < now()")).unwrap_err();
        assert!(error.contains("now()"), "{error}");
    }
}

const TYPES: &str = r#"
model T {
    id Int      @id
    i2 Int      @db.SmallInt
    i4 Int
    i8 BigInt
    nu Decimal
    f4 Float    @db.Real
    f8 Float    @db.DoublePrecision
    tx String
    vc String   @db.VarChar(20)
    bc String   @db.Char(5)
    ci String   @db.Citext
    ts DateTime @db.Timestamp
    tz DateTime @db.Timestamptz
    da DateTime @db.Date
}
"#;

/// Every pair of types, as PostgreSQL 16 stores it: `declared => stored`.
/// Read back, each is what was declared, and nothing else is.
#[test]
fn postgres_casts_are_told_from_ones_someone_wrote() {
    let schema = prax_schema::validate_schema(TYPES).unwrap();
    let model = &schema.models["T"];
    for line in include_str!("postgres_casts.txt").lines() {
        let (declared, stored) = line.split_once(" => ").unwrap();
        let read = declared_condition(stored, model, &schema)
            .unwrap_or_else(|| panic!("{line}: not read"));
        let resolved = |text: &str| {
            let expr = SchemaExpr::parse(text).unwrap();
            normalized(&expr.resolve(&model.fields, &schema).unwrap())
        };
        let prax_schema::ast::AttributeValue::Expr(read) = read else {
            panic!("{line}: {read:?}");
        };
        assert_eq!(resolved(&read.to_string()), resolved(declared), "{line}");
    }
    for stored in [
        "((i4)::text < (i8)::text)",
        "((ci)::text = 'ADMIN'::text)",
        "((tx)::bpchar = 'x'::bpchar)",
        "(tx = ('x '::bpchar)::text)",
        "((vc)::integer = 1)",
        "((f8)::integer = 1)",
        "((nu)::integer = i4)",
        "((i8)::integer = i4)",
        "((i4)::numeric = 1)",
        "((tz)::timestamp without time zone < now())",
        "((ts)::timestamp with time zone < now())",
        "(lower(ci) = 'a'::citext)",
        "((vc)::citext = 'a'::citext)",
        "(COALESCE(i2, '1'::smallint) = 1)",
        "(f8 <> (16777217)::real)",
        "(f8 = ('16777217'::real)::double precision)",
        "(ci = 'ADMIN'::text)",
        "(tx = ('abc'::\"char\")::text)",
        "((id > 0) AND ('a'::citext = 'A'::citext))",
        "(vc = ANY (ARRAY['a'::text]))",
    ] {
        assert_eq!(declared_condition(stored, model, &schema), None, "{stored}");
    }
}

/// What a user writes PostgreSQL has not read yet: a literal's cast decides
/// the operator.
#[test]
fn a_literals_cast_is_part_of_a_written_condition() {
    let schema = prax_schema::validate_schema(TYPES).unwrap();
    let read = |sql: &str| {
        parse_catalog(sql).and_then(|read| compared(&read, &schema.models["T"], &schema))
    };
    for (a, b, same) in [
        ("ci = 'A'", "ci = 'A'::text", false),
        // Types by other names, and ones that are not known.
        ("ci = 'A'", "ci = 'A'::varchar", false),
        ("ci in ('A','B')", "ci in ('A'::varchar,'B')", false),
        ("ci = 'A'", "ci = 'A'::char", false),
        ("tx = 'abc'", "tx = 'abc'::char", false),
        ("ci = 'A'", "ci = 'A'::pg_catalog.text", false),
        // `text = citext` is compared as text.
        ("tx = 'A'", "tx = 'A'::public.citext", true),
        ("ci = 'A'", "ci = 'A'::public.citext", true),
        ("ci = 'A'", "ci = 'A'::public.other", false),
        ("tx = 'A'", "tx = 'A'::varchar", true),
        ("i4 = 1", "i4 = 1::int4", true),
        // A list takes the type of a `real` column, an array does not.
        ("f4 in (16777217, 5)", "f4 in (16777217::float8, 5)", false),
        ("f4 in (16777217, 5)", "f4 = any(array[16777217, 5])", false),
        (
            "f4 in (16777217, 5)",
            "f4 = ANY (ARRAY[(16777217)::real, (5)::real])",
            true,
        ),
        (
            "f8 in (16777217, 5)",
            "f8 = ANY (ARRAY[(16777217)::real, (5)::real])",
            false,
        ),
        (
            "coalesce(f4, 16777217) = f4",
            "coalesce(f4, (16777217)::real) = f4",
            true,
        ),
        (
            "coalesce(f4, 16777217) = f8",
            "coalesce(f4, 16777217::float8) = f8",
            false,
        ),
        ("ci in ('A','B')", "ci = any(array['A','B'])", false),
        ("tx in ('A','B')", "tx = any(array['A','B'])", true),
        // Texts take the type of the others in an array.
        (
            "ci = any(array['A','B'])",
            "ci = any(array['A'::citext,'B'])",
            false,
        ),
        (
            "tx = any(array['A','B'])",
            "tx = any(array['A','B'::citext])",
            true,
        ),
        ("ci in ('A','B')", "ci = any(array['A'::citext,'B'])", true),
        // One value is compared as `=` compares it, but in an array.
        ("f4 = 16777217", "f4 = any(array[16777217::real])", false),
        ("f4 = 16777217", "f4 in (16777217::real)", false),
        ("f4 in (16777217)", "f4 = 16777217", true),
        ("f4 in (5)", "f4 = any(array[5])", true),
        // A `char`'s spaces at the end are none.
        ("tx in ('a ','b')", "tx in ('a '::bpchar,'b')", false),
        ("tx in ('a ','b')", "tx in ('a ','b'::bpchar)", false),
        (
            "tx = any(array['a ','b'])",
            "tx = any(array['a ','b'::bpchar])",
            false,
        ),
        ("tx in ('a ')", "tx in ('a '::bpchar)", false),
        ("bc = any(array['a ','b'])", "bc in ('a ','b'::text)", false),
        (
            "bc in ('a ','b')",
            "bc = ANY (ARRAY['a '::bpchar, 'b'::bpchar])",
            true,
        ),
        ("tx in ('a ','b')", "tx = any(array['a ','b'])", true),
        // A list is of `real`s with one, and the column too; an array is not.
        ("nu in (1::real, 2)", "nu = any(array[1::real, 2])", false),
        (
            "coalesce(16777217::float8, 5) = f8",
            "coalesce(16777217::real, 5::real) = f8",
            false,
        ),
        ("ci = 'A'", "ci = 'A'::citext", true),
        ("ci in ('A','B')", "ci in ('A'::text,'B'::text)", false),
        ("ci in ('A','B')", "ci in ('A','B'::text)", false),
        ("f8 = 16777217", "f8 = 16777217::real", false),
        ("vc = 'A'", "(vc)::text = 'A'::text", true),
        ("i4 = 1", "i4 = 1::numeric", false),
        ("i4 in (1, 2)", "i4 in (1, 2::numeric)", false),
        ("bc = 'a '", "bc = 'a '::bpchar", true),
        ("tx = 'a '", "tx = 'a '::bpchar", false),
        (
            "coalesce('a', 'b') = tx",
            "coalesce('a'::text, 'b'::text) = tx",
            true,
        ),
    ] {
        assert_eq!(read(a).is_some() && read(a) == read(b), same, "{a} / {b}");
    }
}

#[test]
fn enum_values_are_renamed_in_conditions_that_are_not_read() {
    let rename =
        |name: &str, value: &str| (name == "Mood" && value == "Bad").then(|| "it's".to_string());
    let renamed = |sql| super::with_renamed_literals(sql, rename);
    assert_eq!(
        renamed("((mood = 'Bad'::\"Mood\") AND (t ~~ 'Bad'::text) AND (o = 'Bad'::\"Other\"))"),
        "((mood = 'it''s'::\"Mood\") AND (t ~~ 'Bad'::text) AND (o = 'Bad'::\"Other\"))"
    );
    assert_eq!(
        renamed("(mood = ANY ('{Good,Bad}'::\"Mood\"[]))"),
        "(mood = ANY ('{Good,it''s}'::\"Mood\"[]))"
    );
    assert_eq!(
        renamed("(mood = ANY ('{Good}'::\"Mood\"[]))"),
        "(mood = ANY ('{Good}'::\"Mood\"[]))"
    );
    // Another schema's is another enum.
    let other = "((o = 'Bad'::other.\"Mood\") AND (o = ANY ('{Bad}'::other.\"Mood\"[])))";
    assert_eq!(renamed(other), other);
    assert_eq!(
        renamed("(t ~~ '''Bad''::\"Mood\"'::text)"),
        "(t ~~ '''Bad''::\"Mood\"'::text)"
    );
}

/// PostgreSQL names the schema of a type that is not on the search path.
#[test]
fn a_type_of_the_schema_that_is_read_is_its_own() {
    let own = |sql: &str| super::without_schema(sql, "a b");
    assert_eq!(
        own(
            "((s = 'x'::\"a b\".\"State\") AND (t = '\"a b\".y'::text) AND (o = 'x'::c.\"State\"))"
        ),
        "((s = 'x'::\"State\") AND (t = '\"a b\".y'::text) AND (o = 'x'::c.\"State\"))"
    );
    assert_eq!(
        own("(s = ANY ('{x}'::\"a b\".st[]))"),
        "(s = ANY ('{x}'::st[]))"
    );
    let other = parse_catalog("(s = 'x'::c.\"State\")");
    assert_ne!(other, parse_catalog("(s = 'x'::\"State\")"));
}
