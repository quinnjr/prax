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
