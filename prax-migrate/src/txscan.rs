//! Detect top-level transaction-control statements in migration SQL.
//!
//! A transactional step runs inside a transaction that prax opens, together
//! with the step's `StepApplied` event. A `BEGIN`, `START TRANSACTION`,
//! `COMMIT`, `ROLLBACK`, `ABORT`, `END` or `PREPARE TRANSACTION` statement
//! in it would end or
//! nest that transaction and break the step's atomicity, so such steps are
//! refused when the migration is loaded.
//!
//! "Top-level" means the first keyword of a statement, where statements are
//! separated by `;` outside:
//!
//! - single-quoted strings (`'...'`, `''` escapes; `E'...'` with backslash
//!   escapes),
//! - double-quoted identifiers (`"end"`),
//! - dollar-quoted bodies (`$$...$$`, `$tag$...$tag$`), so PL/pgSQL
//!   `BEGIN ... END` blocks in function bodies and `DO` blocks never count,
//! - comments (`-- ...` and nested `/* ... */`),
//! - `BEGIN ... END` blocks: SQL-standard function bodies (`BEGIN ATOMIC
//!   ... END`) and, in a `CREATE [OR REPLACE] FUNCTION / PROCEDURE /
//!   TRIGGER / EVENT` statement, other dialects' routine bodies, whose inner
//!   `;` do not end the statement. Any other `BEGIN` that is not the first
//!   word of its statement is an identifier (`ADD COLUMN begin date`), as
//!   is one in a routine's signature (`f(begin date)`, `RETURNS TABLE
//!   (begin date)`, `UPDATE OF x, begin`),
//! - `CASE ... END` expressions.
//!
//! `AS end`, `t.end` and `t.begin` are names, never block keywords.

/// The first top-level transaction-control statement in `sql` (see the
/// module docs), as its keyword(s) in upper case, or `None`.
pub(crate) fn transaction_control_statement(sql: &str) -> Option<&'static str> {
    let tokens = tokenize(sql);
    // Open `BEGIN ... END` / `CASE ... END` blocks; `;` inside one does not
    // end the statement.
    let mut depth = 0usize;
    // The next token is the first of a top-level statement.
    let mut at_start = true;
    // The current top-level statement defines a routine (function,
    // procedure, trigger, event), whose body a bare `BEGIN` may open.
    let mut in_routine = false;
    // Parentheses open in the current statement outside blocks: a routine's
    // parameter list or `RETURNS TABLE (...)`, never its body.
    let mut parens = 0usize;
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        let prev = i.checked_sub(1).map(|p| &tokens[p]);
        i += 1;
        let word = match token {
            Token::Semicolon => {
                if depth == 0 {
                    at_start = true;
                    in_routine = false;
                    parens = 0;
                }
                continue;
            }
            Token::LParen => {
                at_start = false;
                if depth == 0 {
                    parens += 1;
                }
                continue;
            }
            Token::RParen => {
                at_start = false;
                if depth == 0 {
                    parens = parens.saturating_sub(1);
                }
                continue;
            }
            Token::Dot | Token::Comma | Token::Other => {
                at_start = false;
                continue;
            }
            Token::Word(word) => word.as_str(),
        };
        if at_start && depth == 0 {
            at_start = false;
            match word {
                "BEGIN" => {
                    return Some("BEGIN");
                }
                "COMMIT" => {
                    return Some("COMMIT");
                }
                "ROLLBACK" => {
                    return Some("ROLLBACK");
                }
                "ABORT" => {
                    return Some("ABORT");
                }
                "END" => {
                    return Some("END");
                }
                "START" => {
                    if next_word_is(&tokens, i, "TRANSACTION") {
                        return Some("START TRANSACTION");
                    }
                }
                "PREPARE" => {
                    if next_word_is(&tokens, i, "TRANSACTION") {
                        return Some("PREPARE TRANSACTION");
                    }
                }
                "CREATE" => {
                    in_routine = defines_routine(&tokens[i..]);
                }
                _ => {}
            }
            continue;
        }
        // `t.begin` / `t.end` / `AS end` name a column or an alias.
        let is_name =
            matches!(prev, Some(Token::Dot)) || matches!(prev, Some(Token::Word(w)) if w == "AS");
        if is_name {
            continue;
        }
        match word {
            // A `BEGIN` that does not start its statement opens a body when
            // it is `BEGIN ATOMIC` (SQL-standard function bodies), when it
            // is nested in a body, or when it is in a routine definition
            // (another dialect's procedure, trigger or event body) outside
            // the signature: not in parentheses (`f(begin date)`, `RETURNS
            // TABLE (begin date)`) and not in a column list (`UPDATE OF x,
            // begin`). Anywhere else (`ADD COLUMN begin date`) it is an
            // identifier.
            "BEGIN" => {
                let in_column_list = matches!(prev, Some(Token::Comma))
                    || matches!(prev, Some(Token::Word(w)) if w == "OF");
                let opens_body = in_routine && parens == 0 && !in_column_list;
                if depth > 0 || opens_body || next_word_is(&tokens, i, "ATOMIC") {
                    depth += 1;
                }
            }
            "CASE" => {
                depth += 1;
            }
            "END" => {
                // `END IF` / `END LOOP` / ... close constructs that did not
                // open a block here; `END CASE` closes a `CASE`.
                match tokens.get(i) {
                    Some(Token::Word(next))
                        if matches!(next.as_str(), "IF" | "LOOP" | "WHILE" | "REPEAT" | "FOR") =>
                    {
                        i += 1;
                    }
                    Some(Token::Word(next)) if next == "CASE" => {
                        i += 1;
                        depth = depth.saturating_sub(1);
                    }
                    _ => {
                        depth = depth.saturating_sub(1);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether `tokens[i]` is the word `expected`.
fn next_word_is(tokens: &[Token], i: usize, expected: &str) -> bool {
    matches!(tokens.get(i), Some(Token::Word(w)) if w == expected)
}

/// Whether the statement after its leading `CREATE` (`rest`) defines a
/// routine: `CREATE [OR REPLACE] [CONSTRAINT] FUNCTION | PROCEDURE |
/// TRIGGER | EVENT`, allowing a MySQL `DEFINER = ...` clause before the
/// kind.
fn defines_routine(rest: &[Token]) -> bool {
    let mut in_definer = false;
    for token in rest {
        match token {
            Token::Word(w) => match w.as_str() {
                "FUNCTION" | "PROCEDURE" | "TRIGGER" | "EVENT" => {
                    return true;
                }
                "OR" | "REPLACE" | "CONSTRAINT" => {}
                "DEFINER" => {
                    in_definer = true;
                }
                _ => {
                    if !in_definer {
                        return false;
                    }
                }
            },
            Token::Semicolon => {
                return false;
            }
            Token::Dot | Token::Comma | Token::LParen | Token::RParen | Token::Other => {
                if !in_definer {
                    return false;
                }
            }
        }
    }
    false
}

/// Whether `sql` holds any statement: something other than whitespace,
/// comments and bare `;`.
pub(crate) fn has_statement(sql: &str) -> bool {
    tokenize(sql).iter().any(|t| *t != Token::Semicolon)
}

/// A view's SQL, split from how it ends.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ViewQuery<'a> {
    /// The query, without the semicolons and comments after it, nor its
    /// `WITH [NO] DATA`.
    pub(crate) query: &'a str,
    /// `Some(true)` when it ended `WITH DATA`, `Some(false)` when it ended
    /// `WITH NO DATA`.
    pub(crate) with_data: Option<bool>,
}

/// Split view SQL `sql` from how it ends. Meant for PostgreSQL's SQL.
pub(crate) fn view_query(sql: &str) -> ViewQuery<'_> {
    let mut tokens = tokenize_spans(sql);
    while matches!(tokens.last(), Some((Token::Semicolon, _))) {
        tokens.pop();
    }
    let ends_with = |words: &[&str]| {
        tokens.len() > words.len()
            && tokens[tokens.len() - words.len()..]
                .iter()
                .zip(words)
                .all(|((token, _), word)| matches!(token, Token::Word(w) if w == word))
    };
    let (with_data, suffix) = if ends_with(&["WITH", "NO", "DATA"]) {
        (Some(false), 3)
    } else if ends_with(&["WITH", "DATA"]) {
        (Some(true), 2)
    } else {
        (None, 0)
    };
    tokens.truncate(tokens.len() - suffix);
    let end = tokens.last().map_or(sql.len(), |(_, end)| *end);
    ViewQuery {
        query: &sql[..end],
        with_data,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    /// A bare word (keyword or unquoted identifier), upper-cased.
    Word(String),
    Semicolon,
    /// `.`, so `t.begin` / `t.end` are known to be column names.
    Dot,
    /// `,`, so a `begin` in a column list is known to be a name.
    Comma,
    /// `(` and `)`, so a `begin` in a routine's signature is known to be a
    /// name.
    LParen,
    RParen,
    /// Anything else: punctuation, numbers, strings, quoted identifiers,
    /// dollar-quoted bodies.
    Other,
}

fn is_word_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_word_char(b: u8) -> bool {
    is_word_start(b) || b.is_ascii_digit() || b == b'$'
}

/// Split `sql` into tokens, dropping whitespace and comments.
fn tokenize(sql: &str) -> Vec<Token> {
    tokenize_spans(sql).into_iter().map(|(t, _)| t).collect()
}

/// [`tokenize`], each token with the index just past it.
fn tokenize_spans(sql: &str) -> Vec<(Token, usize)> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = skip_block_comment(bytes, i);
        } else if b == b';' {
            tokens.push((Token::Semicolon, i + 1));
            i += 1;
        } else if b == b'.' {
            tokens.push((Token::Dot, i + 1));
            i += 1;
        } else if b == b',' {
            tokens.push((Token::Comma, i + 1));
            i += 1;
        } else if b == b'(' {
            tokens.push((Token::LParen, i + 1));
            i += 1;
        } else if b == b')' {
            tokens.push((Token::RParen, i + 1));
            i += 1;
        } else if b == b'\'' {
            i = skip_quoted(bytes, i, b'\'', false);
            tokens.push((Token::Other, i));
        } else if b == b'"' {
            i = skip_quoted(bytes, i, b'"', false);
            tokens.push((Token::Other, i));
        } else if b == b'$' {
            match dollar_tag_end(bytes, i) {
                Some(tag_end) => {
                    i = skip_dollar_body(bytes, i, tag_end);
                }
                None => {
                    i += 1;
                }
            }
            tokens.push((Token::Other, i));
        } else if is_word_start(b) {
            let start = i;
            while i < bytes.len() && is_word_char(bytes[i]) {
                i += 1;
            }
            let word = &sql[start..i];
            if bytes.get(i) == Some(&b'\'') && word.eq_ignore_ascii_case("e") {
                // `E'...'`: an escape string, where `\'` does not end it.
                i = skip_quoted(bytes, i, b'\'', true);
                tokens.push((Token::Other, i));
            } else {
                tokens.push((Token::Word(word.to_ascii_uppercase()), i));
            }
        } else {
            i += 1;
            tokens.push((Token::Other, i));
        }
    }
    tokens
}

/// Index just past the (possibly nested) block comment starting at `start`.
fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    i
}

/// Index just past the `quote`-delimited token starting at `start`; a
/// doubled quote is an escaped quote, and with `backslash` so is `\'`.
fn skip_quoted(bytes: &[u8], start: usize, quote: u8, backslash: bool) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if backslash && bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// When a dollar-quote opening tag (`$$` or `$tag$`) starts at `start`,
/// the index just past it.
fn dollar_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if let Some(&first) = bytes.get(i)
        && first != b'$'
    {
        // `$1` is a parameter, not a tag.
        if !(first.is_ascii_alphabetic() || first == b'_' || first >= 0x80) {
            return None;
        }
        while i < bytes.len() && (is_word_start(bytes[i]) || bytes[i].is_ascii_digit()) {
            i += 1;
        }
    }
    (bytes.get(i) == Some(&b'$')).then_some(i + 1)
}

/// Index just past the dollar-quoted body whose opening tag spans
/// `start..tag_end`.
fn skip_dollar_body(bytes: &[u8], start: usize, tag_end: usize) -> usize {
    let tag = &bytes[start..tag_end];
    let mut i = tag_end;
    while i + tag.len() <= bytes.len() {
        if &bytes[i..i + tag.len()] == tag {
            return i + tag.len();
        }
        i += 1;
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::transaction_control_statement as tc;
    use super::{ViewQuery, view_query};

    #[test]
    fn a_view_query_is_split_from_how_it_ends() {
        for (sql, query, with_data) in [
            ("SELECT 1", "SELECT 1", None),
            (" SELECT 1 ; ;\n", " SELECT 1", None),
            ("SELECT 1 -- tail", "SELECT 1", None),
            ("SELECT 1 /* a; */; -- b", "SELECT 1", None),
            ("SELECT 1 -- in\n + 1", "SELECT 1 -- in\n + 1", None),
            ("SELECT 'a;b'", "SELECT 'a;b'", None),
            ("SELECT ';--'", "SELECT ';--'", None),
            ("SELECT \"é\"", "SELECT \"é\"", None),
            ("SELECT 1 with data;", "SELECT 1", Some(true)),
            ("SELECT 1 WITH /* x */ NO\nDATA", "SELECT 1", Some(false)),
            ("SELECT 1 AS no, data", "SELECT 1 AS no, data", None),
            ("SELECT 'WITH NO DATA'", "SELECT 'WITH NO DATA'", None),
            ("", "", None),
            ("-- only", "-- only", None),
        ] {
            assert_eq!(view_query(sql), ViewQuery { query, with_data }, "{sql}");
        }
    }

    #[test]
    fn plain_ddl_has_none() {
        assert_eq!(tc(""), None);
        assert_eq!(tc("CREATE TABLE t (id INT);"), None);
        assert_eq!(
            tc("CREATE TABLE t (id INT); ALTER TABLE t ADD COLUMN c INT;"),
            None
        );
    }

    #[test]
    fn top_level_transaction_control_is_found() {
        assert_eq!(tc("BEGIN; CREATE TABLE t (id INT); COMMIT;"), Some("BEGIN"));
        assert_eq!(tc("begin;"), Some("BEGIN"));
        assert_eq!(tc("BEGIN WORK;"), Some("BEGIN"));
        assert_eq!(tc("BEGIN ISOLATION LEVEL SERIALIZABLE;"), Some("BEGIN"));
        assert_eq!(tc("CREATE TABLE t (id INT);\nCOMMIT;"), Some("COMMIT"));
        assert_eq!(tc("CREATE TABLE t (id INT); commit"), Some("COMMIT"));
        assert_eq!(tc("CREATE TABLE t (id INT); ROLLBACK;"), Some("ROLLBACK"));
        assert_eq!(tc("SELECT 1; END;"), Some("END"));
        assert_eq!(tc("SELECT 1; ABORT;"), Some("ABORT"));
        assert_eq!(
            tc("START TRANSACTION; SELECT 1;"),
            Some("START TRANSACTION")
        );
        assert_eq!(
            tc("start transaction isolation level serializable;"),
            Some("START TRANSACTION")
        );
        assert_eq!(tc("COMMIT PREPARED 'x';"), Some("COMMIT"));
        assert_eq!(tc("ROLLBACK PREPARED 'x';"), Some("ROLLBACK"));
    }

    #[test]
    fn statements_after_comments_and_strings_are_still_found() {
        assert_eq!(tc("-- set up\nBEGIN;"), Some("BEGIN"));
        assert_eq!(tc("/* a /* nested */ comment */ COMMIT;"), Some("COMMIT"));
        assert_eq!(tc("SELECT 'a;b'; COMMIT;"), Some("COMMIT"));
        assert_eq!(tc("SELECT $$ ; $$; COMMIT;"), Some("COMMIT"));
        assert_eq!(
            tc("SELECT CASE WHEN true THEN 1 END; COMMIT;"),
            Some("COMMIT")
        );
        assert_eq!(
            tc("CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; END; COMMIT;"),
            Some("COMMIT")
        );
    }

    #[test]
    fn plpgsql_bodies_do_not_count() {
        let function = "CREATE OR REPLACE FUNCTION touch() RETURNS trigger AS $$\n\
                        BEGIN\n  NEW.updated_at = now();\n  RETURN NEW;\nEND;\n\
                        $$ LANGUAGE plpgsql;";
        assert_eq!(tc(function), None);
        let tagged = "CREATE FUNCTION f() RETURNS void AS $body$\nBEGIN\n  COMMIT;\nEND\n\
                      $body$ LANGUAGE plpgsql;";
        assert_eq!(tc(tagged), None);
        assert_eq!(tc("DO $$ BEGIN RAISE NOTICE 'x'; END $$;"), None);
        assert_eq!(
            tc("DO $prax$ BEGIN RAISE EXCEPTION 'end;'; END $prax$;"),
            None
        );
        // A `$$` inside a tagged body does not end it.
        assert_eq!(tc("DO $a$ BEGIN PERFORM '$$'; END; $a$; SELECT 1;"), None);
    }

    #[test]
    fn begin_atomic_bodies_do_not_count() {
        let sql = "CREATE FUNCTION add(a int, b int) RETURNS int LANGUAGE sql\n\
                   BEGIN ATOMIC\n  SELECT a + b;\nEND;\n\
                   CREATE PROCEDURE p() LANGUAGE sql BEGIN ATOMIC INSERT INTO t VALUES (1); END;";
        assert_eq!(tc(sql), None);
        // Nested CASE inside a BEGIN ATOMIC body.
        let nested = "CREATE FUNCTION f(x int) RETURNS int LANGUAGE sql BEGIN ATOMIC \
                      SELECT CASE WHEN x > 0 THEN 1 ELSE 0 END; END; SELECT 1;";
        assert_eq!(tc(nested), None);
    }

    #[test]
    fn other_dialect_bodies_do_not_count() {
        let trigger = "CREATE TRIGGER trg AFTER INSERT ON t BEGIN\n  \
                       UPDATE u SET n = n + 1;\nEND;";
        assert_eq!(tc(trigger), None);
        let procedure = "CREATE PROCEDURE p() BEGIN\n  IF 1 THEN SELECT 1; END IF;\n  \
                         WHILE 0 DO SELECT 2; END WHILE;\n  \
                         CASE 1 WHEN 1 THEN SELECT 3; END CASE;\n  \
                         BEGIN SELECT 4; END;\nEND;\nSELECT 5;";
        assert_eq!(tc(procedure), None);
    }

    #[test]
    fn keywords_in_strings_identifiers_and_comments_do_not_count() {
        assert_eq!(tc("INSERT INTO log VALUES ('COMMIT');"), None);
        assert_eq!(tc("INSERT INTO log VALUES ('x'';\nCOMMIT;');"), None);
        assert_eq!(tc("INSERT INTO log VALUES (E'it\\'s;\nCOMMIT;');"), None);
        assert_eq!(tc("SELECT 1; -- COMMIT;\nSELECT 2;"), None);
        assert_eq!(
            tc("SELECT 1; /* ; COMMIT; /* ; END; */ ; ROLLBACK; */ SELECT 2;"),
            None
        );
        assert_eq!(tc("ALTER TABLE t ADD COLUMN \"end\" INT;"), None);
        assert_eq!(tc("SELECT 1;\n\"end\";"), None);
        assert_eq!(
            tc("CREATE TABLE \"commit\" (\"begin\" INT, \"end\" INT);"),
            None
        );
    }

    #[test]
    fn similar_statements_do_not_count() {
        assert_eq!(tc("COMMENT ON TABLE t IS 'commit log';"), None);
        assert_eq!(tc("COMMENT ON COLUMN t.\"end\" IS 'END';"), None);
        assert_eq!(tc("CREATE TEMP TABLE tmp (id INT) ON COMMIT DROP;"), None);
        assert_eq!(tc("SELECT 1 AS committed; SELECT starts FROM t;"), None);
        assert_eq!(tc("START_TIME;"), None);
        assert_eq!(tc("SAVEPOINT s; RELEASE SAVEPOINT s;"), None);
        assert_eq!(tc("SELECT $1, a$b$ FROM t; SELECT 1;"), None);
        assert_eq!(tc("SELECT CASE WHEN a THEN 'end' END FROM t;"), None);
    }

    #[test]
    fn begin_as_an_identifier_does_not_open_a_block() {
        // `begin` is not reserved in PostgreSQL: a column may be named so.
        assert_eq!(
            tc("ALTER TABLE t ADD COLUMN begin date; COMMIT;"),
            Some("COMMIT")
        );
        assert_eq!(
            tc("CREATE TABLE t (begin date, x int); ROLLBACK;"),
            Some("ROLLBACK")
        );
        assert_eq!(
            tc("SELECT begin FROM t; SELECT t.begin FROM t; END;"),
            Some("END")
        );
        assert_eq!(tc("ALTER TABLE t ADD COLUMN begin date;"), None);
    }

    #[test]
    fn begin_opens_a_block_only_in_routines_or_as_begin_atomic() {
        // `BEGIN ATOMIC` anywhere, and `BEGIN` in a routine definition.
        assert_eq!(
            tc(
                "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC \
                SELECT 1; END; COMMIT;"
            ),
            Some("COMMIT")
        );
        assert_eq!(
            tc("CREATE OR REPLACE PROCEDURE p() BEGIN SELECT 1; END; SELECT 2;"),
            None
        );
        assert_eq!(
            tc("CREATE CONSTRAINT TRIGGER trg AFTER INSERT ON t BEGIN SELECT 1; END; SELECT 2;"),
            None
        );
    }

    /// `begin` as a routine's parameter or return column, or in a
    /// trigger's `UPDATE OF` column list, is a name: it does not open a
    /// body, so a later top-level `COMMIT` is still found.
    #[test]
    fn begin_in_a_routine_signature_is_a_name() {
        assert_eq!(
            tc(
                "CREATE FUNCTION f(begin date) RETURNS date LANGUAGE sql AS $$ SELECT begin $$;\n\
                COMMIT;"
            ),
            Some("COMMIT")
        );
        assert_eq!(
            tc(
                "CREATE OR REPLACE FUNCTION f(x int, begin date) RETURNS TABLE (begin date) \
                AS 'SELECT $2' LANGUAGE sql; COMMIT;"
            ),
            Some("COMMIT")
        );
        assert_eq!(
            tc("CREATE PROCEDURE p(IN begin int) LANGUAGE sql AS $$ SELECT 1 $$; ROLLBACK;"),
            Some("ROLLBACK")
        );
        assert_eq!(
            tc(
                "CREATE TRIGGER trg BEFORE UPDATE OF begin ON t FOR EACH ROW \
                EXECUTE FUNCTION touch(); COMMIT;"
            ),
            Some("COMMIT")
        );
        assert_eq!(
            tc(
                "CREATE TRIGGER trg BEFORE UPDATE OF x, begin ON t FOR EACH ROW \
                EXECUTE FUNCTION touch(); COMMIT;"
            ),
            Some("COMMIT")
        );
        // A body after the signature still opens a block.
        assert_eq!(
            tc("CREATE PROCEDURE p(begin int) BEGIN SELECT 1; END; SELECT 2;"),
            None
        );
        assert_eq!(
            tc(
                "CREATE TRIGGER trg AFTER UPDATE OF begin ON t FOR EACH ROW BEGIN \
                UPDATE u SET n = n + 1; END; SELECT 2;"
            ),
            None
        );
    }

    #[test]
    fn prepare_transaction_is_found() {
        assert_eq!(
            tc("CREATE TABLE t (id INT); PREPARE TRANSACTION 'x';"),
            Some("PREPARE TRANSACTION")
        );
        assert_eq!(tc("prepare transaction 'x';"), Some("PREPARE TRANSACTION"));
        // A prepared statement is not transaction control.
        assert_eq!(tc("PREPARE q AS SELECT 1; EXECUTE q;"), None);
    }

    #[test]
    fn end_as_an_alias_inside_a_body_does_not_close_it() {
        let sql = "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC \
                   SELECT 1 AS end; SELECT t.end FROM t; END; SELECT 2;";
        assert_eq!(tc(sql), None);
        let then_commit = "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC \
                           SELECT 1 AS end; END; COMMIT;";
        assert_eq!(tc(then_commit), Some("COMMIT"));
    }

    #[test]
    fn unterminated_quotes_and_comments_do_not_panic() {
        assert_eq!(tc("SELECT 'abc"), None);
        assert_eq!(tc("SELECT \"abc"), None);
        assert_eq!(tc("SELECT $$abc"), None);
        assert_eq!(tc("/* abc"), None);
        assert_eq!(tc("SELECT E'\\"), None);
        assert_eq!(tc("SELECT 'é'; SELECT 'ü'; COMMIT;"), Some("COMMIT"));
    }
}
