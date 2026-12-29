use super::*;

fn parse(text: &str) -> SchemaExpr {
    SchemaExpr::parse(text).unwrap_or_else(|e| panic!("{text}: {} at {}", e.message, e.offset))
}

fn name(n: &str) -> Box<SchemaExpr> {
    Box::new(SchemaExpr::Name(n.into()))
}

fn binary(l: Box<SchemaExpr>, op: BinaryOp, r: Box<SchemaExpr>) -> Box<SchemaExpr> {
    Box::new(SchemaExpr::Binary(l, op, r))
}

#[test]
fn a_comparison_has_its_operator_and_operands() {
    for (text, op) in [
        ("=", BinaryOp::Eq),
        ("<>", BinaryOp::Ne),
        ("<", BinaryOp::Lt),
        ("<=", BinaryOp::Le),
        (">", BinaryOp::Gt),
        (">=", BinaryOp::Ge),
    ] {
        assert_eq!(
            parse(&format!("number {text} -1")),
            *binary(name("number"), op, Box::new(SchemaExpr::Int(-1)))
        );
    }
}

#[test]
fn and_binds_tighter_than_or_and_not_tighter_than_and() {
    let not_a = Box::new(SchemaExpr::Not(name("a")));
    assert_eq!(
        parse("not a and b or c"),
        *binary(
            binary(not_a, BinaryOp::And, name("b")),
            BinaryOp::Or,
            name("c")
        )
    );
}

#[test]
fn not_applies_to_a_whole_comparison() {
    assert_eq!(
        parse("not a = b"),
        SchemaExpr::Not(binary(name("a"), BinaryOp::Eq, name("b")))
    );
}

#[test]
fn a_set_test_lists_its_values() {
    assert_eq!(
        parse(r#"status not in ["Pending", Running]"#),
        SchemaExpr::In {
            expr: name("status"),
            values: vec![SchemaExpr::Text("Pending".into()), *name("Running")],
            negated: true,
        }
    );
}

/// Every pattern condukt's constraints use is written back as it was read.
#[test]
fn canonical_expressions_are_written_as_read() {
    for text in [
        "number >= 1",
        "sourceRef <> targetRef",
        "status in [Pending, Running]",
        r#"provider not in ["a", "b"]"#,
        "source is null or sourceKey is not null",
        "singleton",
        "revoked = false",
        "iff(state = Merged, mergeCommitSha is not null and mergedAt is not null)",
        "both_or_neither(a, b)",
        "exactly_one(a, b)",
        "not_both(a, b)",
        "not (a is null and b is null)",
        "(a or b) and c",
        "(a = 1) = (b = 2)",
        "a - (b - 1) > 0",
        "a - b - 1 > 0",
        "a + 1 <= b",
        "is_distinct_from(a, b)",
        "coalesce(sentAt, failedAt) < now()",
        r#"lower(email) = "a\"b\\c""#,
    ] {
        assert_eq!(parse(text).to_string(), text);
    }
}

#[test]
fn redundant_parentheses_and_line_breaks_are_dropped() {
    assert_eq!(parse("((a = 1)\n  and (b))").to_string(), "a = 1 and b");
}

/// The keywords are words, not prefixes.
#[test]
fn a_name_may_start_with_a_keyword() {
    assert_eq!(parse("notes = order").to_string(), "notes = order");
    assert_eq!(parse("isActive").to_string(), "isActive");
}

#[test]
fn an_error_says_what_and_where() {
    for (text, offset, message) in [
        ("", 0, "expected"),
        ("a =", 3, "expected"),
        ("a = 1 b", 6, "unexpected"),
        ("a = null", 4, "is null"),
        ("a == 1", 3, "expected"),
        ("a != 1", 2, "<>"),
        ("a < b < c", 6, "parentheses"),
        ("a in []", 6, "at least one"),
        ("(a", 2, "`)`"),
        ("a = \"x", 4, "closed"),
        ("a = 99999999999999999999", 4, "64-bit"),
        ("md5(a) = b", 0, "unknown function `md5`"),
        ("iff(a)", 0, "2 arguments"),
        ("now(a) = b", 0, "no arguments"),
        ("a = é", 4, "unexpected"),
    ] {
        let error = SchemaExpr::parse(text).expect_err(text);
        assert_eq!(error.offset, offset, "{text}: {}", error.message);
        assert!(error.message.contains(message), "{text}: {}", error.message);
    }
}

/// Deep nesting is refused, not a stack overflow.
#[test]
fn deep_nesting_is_an_error() {
    for text in [
        "(".repeat(100_000),
        "not ".repeat(100_000),
        "a and ".repeat(100_000) + "a",
    ] {
        let error = SchemaExpr::parse(&text).unwrap_err();
        assert!(error.message.contains("nested"), "{}", error.message);
    }
}

const SCHEMA: &str = r#"
enum State {
    Open
    Merged @map("merged_state")
}
model Team {
    id    Int  @id
    pulls Pull[]
}
model Pull {
    id        Int       @id
    state     State
    other     Mood?
    title     String?
    sourceRef String    @map("source_ref")
    targetRef String    @map("target_ref")
    revoked   Boolean
    number    Int
    mergedAt  DateTime? @map("merged_at")
    failedAt  DateTime?
    tags      String[]
    teamId    Int
    team      Team      @relation(fields: [teamId], references: [id])
}
enum Mood {
    Good
}
"#;

fn resolve(text: &str) -> Result<SqlExpr, String> {
    let schema = crate::validate_schema(SCHEMA).expect("schema");
    parse(text).resolve(&schema.models["Pull"].fields, &schema)
}

fn column(name: &str) -> Box<SqlExpr> {
    Box::new(SqlExpr::Column(name.into()))
}

fn null(name: &str, negated: bool) -> Box<SqlExpr> {
    Box::new(SqlExpr::IsNull {
        expr: column(name),
        negated,
    })
}

#[test]
fn fields_become_their_columns() {
    assert_eq!(
        resolve("sourceRef <> targetRef").unwrap(),
        SqlExpr::Binary(column("source_ref"), BinaryOp::Ne, column("target_ref"))
    );
}

#[test]
fn enum_variants_become_their_database_values() {
    let merged = || SqlExpr::Text("merged_state".into());
    assert_eq!(
        resolve("state = Merged").unwrap(),
        SqlExpr::Binary(column("state"), BinaryOp::Eq, Box::new(merged()))
    );
    assert_eq!(
        resolve("Merged = state").unwrap(),
        SqlExpr::Binary(Box::new(merged()), BinaryOp::Eq, column("state"))
    );
    assert_eq!(
        resolve("state in [Open, Merged]").unwrap(),
        SqlExpr::In {
            expr: column("state"),
            values: vec![SqlExpr::Text("Open".into()), merged()],
            negated: false,
        }
    );
}

#[test]
fn null_functions_become_what_they_mean() {
    let pair =
        |negated, op| SqlExpr::Binary(null("title", negated), op, null("merged_at", negated));
    for (text, expected) in [
        (
            "both_or_neither(title, mergedAt)",
            pair(false, BinaryOp::Eq),
        ),
        ("exactly_one(title, mergedAt)", pair(false, BinaryOp::Ne)),
        (
            "not_both(title, mergedAt)",
            SqlExpr::Not(Box::new(pair(true, BinaryOp::And))),
        ),
        (
            "iff(title is null, mergedAt is null)",
            pair(false, BinaryOp::Eq),
        ),
    ] {
        assert_eq!(resolve(text).unwrap(), expected, "{text}");
    }
}

#[test]
fn valid_conditions_are_accepted() {
    for text in [
        "revoked",
        "not revoked",
        "revoked = false",
        "number + 1 >= 1",
        "lower(title) = \"x\"",
        "coalesce(mergedAt, failedAt) < now()",
        "is_distinct_from(title, sourceRef)",
        "is_distinct_from(state, Merged)",
        "tags is not null",
        "title in [\"a\", \"b\"]",
        "number not in [1, 2]",
    ] {
        resolve(text).unwrap_or_else(|e| panic!("{text}: {e}"));
    }
}

#[test]
fn invalid_conditions_say_why() {
    for (text, reason) in [
        ("nope is null", "no field `nope`"),
        ("state = Nope", "`State` has no variant `Nope`"),
        ("state = \"Open\"", "without quotes"),
        ("title = 1", "cannot compare"),
        ("number = title", "cannot compare"),
        ("state = other", "cannot compare"),
        ("state < Open", "no order"),
        ("title in [1]", "cannot compare"),
        ("number in [teamId]", "literal"),
        ("number", "not a condition"),
        ("number and revoked", "not a condition"),
        ("title + 1 = 2", "not a number"),
        ("lower(number) = \"x\"", "not text"),
        ("coalesce(title, number) = \"x\"", "cannot compare"),
        ("team is null", "relation"),
        ("tags = tags", "cannot be compared"),
        ("1 = 1", "names no field"),
        ("true", "names no field"),
    ] {
        let error = resolve(text).expect_err(text);
        assert!(error.contains(reason), "{text}: {error}");
    }
}

#[test]
fn a_model_declares_checks() {
    for args in [
        r#"a >= 1 and b in ["x, (y", "]"], map: "m_a""#,
        "\n  a >= 1\n    and b in [\"x, (y\", \"]\"],\n  map: \"m_a\"\n",
        r#"map: "m_a", a >= 1 and b in ["x, (y", "]"]"#,
    ] {
        let schema = crate::validate_schema(&format!(
            "model M {{\n a Int @id\n b String\n @@check({args})\n}}"
        ))
        .unwrap_or_else(|e| panic!("{args}: {e:?}"));
        let attr = schema.models["M"].get_attribute("check").unwrap();
        let expected = parse(r#"a >= 1 and b in ["x, (y", "]"]"#);
        assert_eq!(attr.condition(), Some(expected));
        assert_eq!(attr.get_arg("map").unwrap().as_string(), Some("m_a"));
    }
}

#[test]
fn an_index_condition_is_sql_or_an_expression() {
    use crate::ast::AttributeValue;
    for (text, expected) in [
        (r#""b IS NULL""#, AttributeValue::String("b IS NULL".into())),
        ("b is null", AttributeValue::Expr(parse("b is null"))),
        ("c", AttributeValue::Ident("c".into())),
    ] {
        for attribute in ["index", "unique"] {
            let schema = crate::validate_schema(&format!(
                "model M {{\n a Int @id\n b String?\n c Boolean\n \
                 @@{attribute}([a], where: {text}, map: \"x\")\n}}"
            ))
            .unwrap_or_else(|e| panic!("{text}: {e:?}"));
            let attr = schema.models["M"].get_attribute(attribute).unwrap();
            assert_eq!(attr.get_arg("where"), Some(&expected));
            assert_eq!(attr.get_arg("map").unwrap().as_string(), Some("x"));
        }
    }
}

#[test]
fn an_unreadable_condition_is_a_syntax_error_at_it() {
    let text = "model M {\n a Int @id\n @@check(a == 1)\n}";
    let Err(crate::SchemaError::SyntaxError { span, message, .. }) = crate::parse_schema(text)
    else {
        panic!("a syntax error");
    };
    assert_eq!(span.offset(), text.find("= 1").unwrap());
    assert!(message.contains("expected"), "{message}");
}

#[test]
fn invalid_checks_are_schema_errors() {
    for (body, reason) in [
        ("@@check(nope is null)", "no field `nope`"),
        ("@@check(\"a > 1\")", "not a condition"),
        ("@@check(map: \"x\")", "needs a condition"),
        ("@@check(a > 1, a > 2)", "one condition"),
        ("@@check(a > 1, foo: 2)", "unknown option `foo:`"),
        ("@@check(a > 1, map: 2)", "`map:`"),
        (
            "@@check(a > 1, map: \"x\")\n @@check(a > 2, map: \"x\")",
            "`x`",
        ),
        ("@@index([a], where: nope is null)", "no field `nope`"),
        ("@@index([a], where: a)", "not a condition"),
        ("@@index([a], where: a > 1 and now() is null)", "`now()`"),
    ] {
        let error = crate::validate_schema(&format!("model M {{\n a Int @id\n {body}\n}}"))
            .expect_err(body);
        assert!(format!("{error:?}").contains(reason), "{body}: {error:?}");
    }
    let view = "model M {\n a Int @id\n}\nview V {\n a Int @unique\n \
                @@sql(\"SELECT a FROM M\")\n @@check(a > 1)\n}";
    let error = crate::validate_schema(view).expect_err("a view has no checks");
    assert!(format!("{error:?}").contains("@@check"), "{error:?}");
}

#[test]
fn a_comment_may_end_any_line_of_a_check() {
    let schema = crate::validate_schema(
        "model T {\n  id Int @id\n  a Int\n  @@check(\n    a > 0 // positive, (\"really\"\n    \
         and a < 9 // small)\n  )\n}\n",
    )
    .unwrap();
    let check = &schema.models["T"].attributes[0];
    assert_eq!(check.condition().unwrap().to_string(), "a > 0 and a < 9");
    assert_eq!(
        SchemaExpr::parse("a = \"// text\"").unwrap().to_string(),
        "a = \"// text\""
    );
}

/// Each `+` nests PostgreSQL's parentheses one deeper.
#[test]
fn a_very_long_sum_is_refused() {
    let sum = |n| "a + ".repeat(n) + "1 > 0";
    assert!(SchemaExpr::parse(&sum(100)).is_ok());
    assert!(SchemaExpr::parse(&sum(101)).is_err());
}

#[test]
fn a_native_type_says_what_a_string_is_compared_with() {
    let check = |field: &str, condition: &str| {
        crate::validate_schema(&format!(
            "model T {{\n  id Int @id\n  {field}\n  b String @db.Uuid\n  \
             @@check({condition})\n}}\n"
        ))
    };
    assert!(check("a String @db.Uuid", "a <> b").is_ok());
    let error = check("a String @db.Uuid", "a <> \"x\"").unwrap_err();
    assert!(
        format!("{error:?}").contains("a UUID with text"),
        "{error:?}"
    );
    assert!(check("a String", "a <> b").is_err());
    assert!(check("a String @db.VarChar(9)", "a <> \"x\"").is_ok());
    assert!(check("a String @db.Inet", "a <> \"x\"").is_err());
    assert!(check("a DateTime @db.Time", "a < now()").is_err());
}

#[test]
fn a_check_is_refused_where_the_database_has_none() {
    let schema = |provider: &str| {
        crate::validate_schema(&format!(
            "datasource db {{\n  provider = \"{provider}\"\n  url = \"x\"\n}}\n\
             model T {{\n  id Int @id\n  @@check(id > 0)\n}}\n"
        ))
    };
    assert!(schema("postgresql").is_ok());
    for provider in ["sqlite", "mysql"] {
        let error = format!("{:?}", schema(provider).unwrap_err());
        assert!(error.contains("@@check is not supported"), "{error}");
    }
}

#[test]
fn a_carriage_return_ends_a_comment() {
    let read = SchemaExpr::parse("a > 0 // c\r and a < 9").unwrap();
    assert_eq!(read.to_string(), "a > 0 and a < 9");
}

#[test]
fn types_postgres_has_no_operator_for_are_not_compared() {
    let check = |condition: &str| {
        crate::validate_schema(&format!(
            "model T {{\n  id Int @id\n  a DateTime @db.Time\n  b DateTime @db.Timetz\n  \
             m Decimal @db.Money\n  n Decimal @db.Money\n  @@check({condition})\n}}\n"
        ))
        .is_ok()
    };
    for (condition, ok) in [
        ("a < b", false),
        ("a = a", true),
        ("m < n", true),
        ("m + n = m", false),
        ("m > 1", false),
    ] {
        assert_eq!(check(condition), ok, "{condition}");
    }
}

/// `@@index`/`@@unique` keys that are expressions.
#[test]
fn an_index_key_is_a_column_or_an_expression() {
    let first = |attribute: &str| {
        let schema = crate::validate_schema(&format!(
            "enum Mood {{\n  Good\n  Bad\n}}\n\nmodel T {{\n  id Int @id\n  email String\n  \
             a DateTime?\n  b DateTime? @map(\"b_at\")\n  mood Mood?\n  tags String[]\n  {attribute}\n}}\n"
        ))
        .map_err(|e| format!("{e:?}"))?;
        let attribute = &schema.models["T"].attributes[0];
        Ok::<_, String>(attribute.first_arg().unwrap().clone())
    };
    for keys in [
        "[lower(email)]",
        "[true]",
        "[coalesce(a, b)]",
        "[id, lower(email)]",
        "[a(sort: Desc), lower(email)]",
        "[a is null, email]",
        "[id + 1]",
        "[coalesce(mood, Bad)]",
    ] {
        let value = first(&format!("@@unique({keys}, map: \"u\")")).unwrap();
        let crate::ast::AttributeValue::IndexKeyList(list) = &value else {
            panic!("{keys}: {value:?}");
        };
        let written: Vec<String> = list.iter().map(ToString::to_string).collect();
        assert_eq!(format!("[{}]", written.join(", ")), keys);
        // It is no list of fields: such an index says nothing of a field.
        assert_eq!(value.index_fields(), None);
        assert_eq!(value.as_field_names(), None);
    }
    // Lists of fields are what they were.
    for keys in ["[id, email]", "[id, a(sort: Desc)]"] {
        let value = first(&format!("@@index({keys})")).unwrap();
        assert_eq!(value.index_fields().unwrap().len(), 2, "{keys}");
    }
    for (keys, problem) in [
        ("[lower(id)]", "not text"),
        ("[lower(missing)]", "no field `missing`"),
        ("[coalesce(a, now())]", "now()"),
        ("[\"x\"]", "names no field"),
        ("[tags is null, coalesce(tags, tags)]", "cannot be compared"),
        ("[a(Desc)]", "a(sort: Desc)"),
        ("[missing, lower(email)]", "missing"),
    ] {
        let error = first(&format!("@@index({keys})")).unwrap_err();
        assert!(error.contains(problem), "{keys}: {error}");
    }
}

#[test]
fn an_expression_key_needs_postgresql() {
    for (provider, ok) in [("postgresql", true), ("mysql", false), ("sqlite", false)] {
        let schema = format!(
            "datasource db {{\n  provider = \"{provider}\"\n  url = \"x\"\n}}\n\nmodel T {{\n  \
             id Int @id\n  email String\n  @@index([lower(email)])\n}}\n"
        );
        assert_eq!(crate::validate_schema(&schema).is_ok(), ok, "{provider}");
    }
}

/// The model of `fields` and `attribute`, or the error.
fn keyed(fields: &str, attribute: &str) -> Result<crate::ast::Model, String> {
    let schema = format!("model T {{\n  id Int @id\n  {fields}\n  {attribute}\n}}\n");
    crate::validate_schema(&schema)
        .map(|s| s.models["T"].clone())
        .map_err(|e| format!("{e:?}"))
}

/// The keys of the only index of `model`.
fn keys_of(model: &crate::ast::Model) -> Vec<crate::ast::IndexKey> {
    let list = model.attributes[0].index_key_list().unwrap();
    list.index_keys().unwrap()
}

/// A field with the name of an order is one a function can take.
#[test]
fn a_field_named_as_an_order_can_be_in_a_key() {
    let fields = "desc String\n  asc String";
    for keys in ["[lower(desc)]", "[id, lower(asc)]"] {
        keyed(fields, &format!("@@index({keys})")).unwrap_or_else(|e| panic!("{keys}: {e}"));
    }
}

/// `true` is a field where there is one of that name, else the constant.
#[test]
fn a_field_named_as_a_constant_is_the_key() {
    use crate::ast::IndexKey;
    let model = keyed("true Boolean", "@@unique([id, true(sort: Desc)])").unwrap();
    assert!(matches!(&keys_of(&model)[1], IndexKey::Field(f) if f.name == "true"));
    let model = keyed("email String", "@@unique([true, lower(email)])").unwrap();
    assert_eq!(keys_of(&model)[0], IndexKey::Expr(SchemaExpr::Bool(true)));
    let error = keyed("email String", "@@index([true(sort: Desc)])").unwrap_err();
    assert!(error.contains("no `sort:`"), "{error}");
}

/// The keys can be given as `fields:`, anywhere; an index has some.
#[test]
fn the_keys_of_an_index_can_be_named() {
    for attribute in [
        "@@unique(fields: [id, lower(email)])",
        "@@unique(map: \"u\", fields: [id, lower(email)])",
        "@@unique(map: \"u\", [id, lower(email)])",
        "@@unique(map: \"u\", [id(sort: Desc), email])",
        "@@unique(map: \"u\", fields: [id(sort: Desc), email])",
    ] {
        let model = keyed("email String", attribute).unwrap_or_else(|e| panic!("{attribute}: {e}"));
        assert_eq!(keys_of(&model).len(), 2, "{attribute}");
    }
    for attribute in [
        "@@index(map: \"u\")",
        "@@unique([])",
        "@@index(email)",
        "@@index",
    ] {
        let error = keyed("email String", attribute).unwrap_err();
        assert!(error.contains("needs a list"), "{attribute}: {error}");
    }
}

/// One list of keys, which a relation can reference wherever it is.
#[test]
fn an_index_has_one_list_of_keys() {
    for attribute in [
        "@@unique([lower(email)], [id])",
        "@@unique([id], fields: [email])",
    ] {
        let error = keyed("email String", attribute).unwrap_err();
        assert!(error.contains("one list"), "{attribute}: {error}");
    }
    let model = keyed("email String", "@@unique(map: \"u\", [id, email])").unwrap();
    let sets = model.unique_key_sets();
    assert!(sets.iter().any(|s| s.fields == ["id", "email"]), "{sets:?}");
}

/// Whether two times are the same, one with a time zone and one without,
/// depends on the session's.
#[test]
fn an_index_does_not_depend_on_the_sessions_time_zone() {
    let fields = "a DateTime?\n  b DateTime? @db.Date\n  c DateTime? @db.Timestamp";
    for (key, ok) in [
        ("coalesce(a, b)", false),
        ("a > c", false),
        ("is_distinct_from(c, a)", false),
        ("coalesce(coalesce(c, b), a) is null", false),
        ("coalesce(c, b)", true),
        ("coalesce(a, a)", true),
        ("a is null and c is null", true),
    ] {
        let found = keyed(fields, &format!("@@index([{key}])"));
        assert_eq!(found.is_ok(), ok, "{key}: {found:?}");
        if key.starts_with("coalesce") && !key.ends_with("null") {
            continue;
        }
        let found = keyed(fields, &format!("@@index([id], where: {key})"));
        assert_eq!(found.is_ok(), ok, "where: {key}: {found:?}");
    }
    // A constraint can.
    keyed(fields, "@@check(a > c)").unwrap();
    let fields = "a DateTime?\n  f Date? @db.Timestamptz\n  d Date?\n  t DateTime? @db.TIMESTAMP";
    for (key, ok) in [
        ("f > d", false),
        ("coalesce(f, a)", true),
        ("a > t", false),
        ("d > t", true),
    ] {
        let found = keyed(fields, &format!("@@index([{key}])"));
        assert_eq!(found.is_ok(), ok, "{key}: {found:?}");
    }
}
