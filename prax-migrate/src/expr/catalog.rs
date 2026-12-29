//! Reading PostgreSQL's conditions back.

use prax_schema::expr::{BinaryOp, SqlExpr};

use super::casts::is_literal;

/// How deep parentheses may nest, and how many operators may be chained:
/// what is beyond is not read.
const MAX_DEPTH: usize = 256;
const MAX_CHAIN: usize = 1000;

/// Read a condition as PostgreSQL writes it (`pg_get_expr`, or
/// `pg_get_constraintdef` without its `CHECK (...)`). `None` when it uses
/// something a schema cannot declare. Every cast is kept.
#[must_use]
pub fn parse_catalog(text: &str) -> Option<SqlExpr> {
    let mut parser = Parser {
        tokens: tokenize(text)?,
        next: 0,
        depth: 0,
        chained: 0,
    };
    let expr = parser.or()?;
    (parser.next == parser.tokens.len()).then_some(expr)
}

/// The columns in an expression as PostgreSQL writes it. `None` when it is
/// not read ([`parse_catalog`]).
#[must_use]
pub fn expression_columns(text: &str) -> Option<Vec<String>> {
    let mut columns = Vec::new();
    crate::checks::columns_of(&parse_catalog(text)?, &mut columns);
    Some(columns)
}

/// `condition` in the one form two spellings PostgreSQL does not tell
/// apart share, to be compared: `a AND (b AND c)` is `a AND b AND c`, and
/// a set of one value is that value.
#[must_use]
pub fn normalized(condition: &SqlExpr) -> SqlExpr {
    let sub = |e: &SqlExpr| Box::new(normalized(e));
    match condition {
        SqlExpr::Binary(_, op @ (BinaryOp::And | BinaryOp::Or), _) => {
            let mut parts = Vec::new();
            flatten(condition, *op, &mut parts);
            parts
                .into_iter()
                .reduce(|left, right| SqlExpr::Binary(Box::new(left), *op, Box::new(right)))
                .unwrap_or_else(|| condition.clone())
        }
        SqlExpr::Binary(left, op, right) => SqlExpr::Binary(sub(left), *op, sub(right)),
        SqlExpr::Not(inner) => SqlExpr::Not(sub(inner)),
        SqlExpr::IsNull { expr, negated } => SqlExpr::IsNull {
            expr: sub(expr),
            negated: *negated,
        },
        SqlExpr::In {
            expr,
            values,
            negated,
        } => match values.as_slice() {
            [one] => {
                let op = if *negated { BinaryOp::Ne } else { BinaryOp::Eq };
                SqlExpr::Binary(sub(expr), op, sub(one))
            }
            _ => SqlExpr::In {
                expr: sub(expr),
                values: values.clone(),
                negated: *negated,
            },
        },
        SqlExpr::IsDistinctFrom(left, right) => SqlExpr::IsDistinctFrom(sub(left), sub(right)),
        SqlExpr::Coalesce(values) => SqlExpr::Coalesce(values.iter().map(normalized).collect()),
        SqlExpr::Lower(inner) => SqlExpr::Lower(sub(inner)),
        SqlExpr::Cast(inner, to) => SqlExpr::Cast(sub(inner), to.clone()),
        SqlExpr::Column(_)
        | SqlExpr::Text(_)
        | SqlExpr::Int(_)
        | SqlExpr::Bool(_)
        | SqlExpr::Now => condition.clone(),
    }
}

/// The operands of a chain of `op`, however it is grouped.
fn flatten(expr: &SqlExpr, op: BinaryOp, parts: &mut Vec<SqlExpr>) {
    match expr {
        SqlExpr::Binary(left, own, right) if *own == op => {
            flatten(left, op, parts);
            flatten(right, op, parts);
        }
        _ => parts.push(normalized(expr)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// An unquoted word, in lower case.
    Word(String),
    /// A `"quoted"` name.
    Quoted(String),
    /// A `'text'` literal.
    Text(String),
    Int(i64),
    Symbol(&'static str),
}

const SYMBOLS: [&str; 15] = [
    "::", "<>", "<=", ">=", "<", ">", "=", "+", "-", "(", ")", "[", "]", ",", ".",
];

fn tokenize(text: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c.is_whitespace() {
            rest = &rest[c.len_utf8()..];
        } else if c == '\'' || c == '"' {
            let (content, after) = quoted(rest, c)?;
            tokens.push(if c == '"' {
                Token::Quoted(content)
            } else {
                Token::Text(content)
            });
            rest = after;
        } else if c.is_ascii_digit() {
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            tokens.push(Token::Int(rest[..end].parse().ok()?));
            rest = &rest[end..];
            // `0.5`, `1e3`
            if rest.starts_with(|c: char| c == '.' || c.is_alphanumeric()) {
                return None;
            }
        } else if c.is_alphabetic() || c == '_' {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                .unwrap_or(rest.len());
            // `E'...'` and the like: another kind of literal.
            if rest[end..].starts_with('\'') {
                return None;
            }
            tokens.push(Token::Word(rest[..end].to_lowercase()));
            rest = &rest[end..];
        } else {
            let symbol = SYMBOLS.into_iter().find(|s| rest.starts_with(s))?;
            tokens.push(Token::Symbol(symbol));
            rest = &rest[symbol.len()..];
        }
    }
    Some(tokens)
}

/// The content of the literal or name `text` starts with, a doubled
/// `quote` being one, and the text after it.
fn quoted(text: &str, quote: char) -> Option<(String, &str)> {
    let mut content = String::new();
    let mut rest = &text[1..];
    loop {
        let end = rest.find(quote)?;
        content.push_str(&rest[..end]);
        rest = &rest[end + 1..];
        match rest.strip_prefix(quote) {
            Some(after) => {
                content.push(quote);
                rest = after;
            }
            None => return Some((content, rest)),
        }
    }
}

/// What a value is cast to, as far as reading it goes, with the type's
/// name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cast {
    Text(&'static str),
    /// `bpchar`, for which spaces at the end are none.
    Char,
    Number(&'static str),
    Moment(&'static str),
    /// An enum, or a type not known here, by its quoted name.
    Named(String),
}

struct Parser {
    tokens: Vec<Token>,
    next: usize,
    depth: usize,
    chained: usize,
}

impl Parser {
    fn eat(&mut self, symbol: &str) -> Option<()> {
        let found = matches!(self.tokens.get(self.next), Some(Token::Symbol(s)) if *s == symbol);
        found.then(|| self.next += 1)
    }

    /// Take `words` if they come next.
    fn eat_words(&mut self, words: &[&str]) -> Option<()> {
        let tokens = self.tokens.get(self.next..self.next + words.len())?;
        let found = tokens
            .iter()
            .zip(words)
            .all(|(token, word)| matches!(token, Token::Word(w) if w == word));
        found.then(|| self.next += words.len())
    }

    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        if self.depth == MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let result = read(self);
        self.depth -= 1;
        result
    }

    fn chain(&mut self) -> Option<()> {
        self.chained += 1;
        (self.chained <= MAX_CHAIN).then_some(())
    }

    fn or(&mut self) -> Option<SqlExpr> {
        let mut left = self.and()?;
        while self.eat_words(&["or"]).is_some() {
            self.chain()?;
            left = SqlExpr::Binary(Box::new(left), BinaryOp::Or, Box::new(self.and()?));
        }
        Some(left)
    }

    fn and(&mut self) -> Option<SqlExpr> {
        let mut left = self.not()?;
        while self.eat_words(&["and"]).is_some() {
            self.chain()?;
            left = SqlExpr::Binary(Box::new(left), BinaryOp::And, Box::new(self.not()?));
        }
        Some(left)
    }

    fn not(&mut self) -> Option<SqlExpr> {
        if self.eat_words(&["not"]).is_some() {
            return Some(SqlExpr::Not(Box::new(self.nested(Self::not)?)));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Option<SqlExpr> {
        let left = self.sum()?;
        for (words, negated) in [(&["is", "null"][..], false), (&["is", "not", "null"], true)] {
            if self.eat_words(words).is_some() {
                return Some(SqlExpr::IsNull {
                    expr: Box::new(left),
                    negated,
                });
            }
        }
        if self.eat_words(&["is", "distinct", "from"]).is_some() {
            let right = self.sum()?;
            return Some(SqlExpr::IsDistinctFrom(Box::new(left), Box::new(right)));
        }
        for (words, negated) in [(&["in"][..], false), (&["not", "in"], true)] {
            if self.eat_words(words).is_some() {
                self.eat("(")?;
                let values = self.literals(")")?;
                return Some(SqlExpr::In {
                    expr: Box::new(left),
                    values,
                    negated,
                });
            }
        }
        let ops = [
            ("=", BinaryOp::Eq),
            ("<>", BinaryOp::Ne),
            ("<=", BinaryOp::Le),
            (">=", BinaryOp::Ge),
            ("<", BinaryOp::Lt),
            (">", BinaryOp::Gt),
        ];
        let Some((_, op)) = ops.into_iter().find(|(s, _)| self.eat(s).is_some()) else {
            return Some(left);
        };
        // `= ANY (ARRAY[...])` is IN, `<> ALL (ARRAY[...])` NOT IN.
        for (word, set_op) in [("any", BinaryOp::Eq), ("all", BinaryOp::Ne)] {
            if self.eat_words(&[word]).is_some() {
                if op != set_op {
                    return None;
                }
                self.eat("(")?;
                // Unlike a list's, an array's values have a type of their
                // own; a text has that of the others, if they have one.
                let values = self.array()?;
                let texts = values.iter().all(|v| matches!(v, SqlExpr::Text(_)));
                let values = values.into_iter().map(|value| {
                    let own = match &value {
                        SqlExpr::Text(_) if texts => "text",
                        SqlExpr::Int(value) if i32::try_from(*value).is_ok() => "integer",
                        SqlExpr::Int(_) => "bigint",
                        _ => return value,
                    };
                    SqlExpr::Cast(Box::new(value), own.to_string())
                });
                let values = values.collect();
                self.eat(")")?;
                return Some(SqlExpr::In {
                    expr: Box::new(left),
                    values,
                    negated: op == BinaryOp::Ne,
                });
            }
        }
        let right = self.sum()?;
        Some(SqlExpr::Binary(Box::new(left), op, Box::new(right)))
    }

    /// `ARRAY['a'::t, 'b'::t]`, perhaps in parentheses and cast.
    fn array(&mut self) -> Option<Vec<SqlExpr>> {
        let mut values = if self.eat("(").is_some() {
            let values = self.nested(Self::array)?;
            self.eat(")")?;
            values
        } else {
            self.eat_words(&["array"])?;
            self.eat("[")?;
            self.literals("]")?
        };
        while self.eat("::").is_some() {
            let cast = self.cast()?;
            self.eat("[")?;
            self.eat("]")?;
            values = values
                .into_iter()
                .map(|value| cast_value(value, cast.clone()))
                .collect::<Option<_>>()?;
        }
        Some(values)
    }

    /// Literals, up to and with `end`.
    fn literals(&mut self, end: &str) -> Option<Vec<SqlExpr>> {
        let mut values = Vec::new();
        loop {
            let value = self.sum()?;
            if !is_literal(&value) {
                return None;
            }
            values.push(value);
            if self.eat(end).is_some() {
                return Some(values);
            }
            self.eat(",")?;
        }
    }

    fn sum(&mut self) -> Option<SqlExpr> {
        let mut left = self.operand()?;
        loop {
            let op = if self.eat("+").is_some() {
                BinaryOp::Add
            } else if self.eat("-").is_some() {
                BinaryOp::Sub
            } else {
                return Some(left);
            };
            self.chain()?;
            left = SqlExpr::Binary(Box::new(left), op, Box::new(self.operand()?));
        }
    }

    fn operand(&mut self) -> Option<SqlExpr> {
        let mut value = if self.eat("(").is_some() {
            let inner = self.nested(Self::or)?;
            self.eat(")")?;
            inner
        } else {
            self.primary()?
        };
        while self.eat("::").is_some() {
            let cast = self.cast()?;
            value = cast_value(value, cast)?;
        }
        Some(value)
    }

    fn primary(&mut self) -> Option<SqlExpr> {
        if self.eat("-").is_some() {
            let Some(Token::Int(value)) = self.tokens.get(self.next) else {
                return None;
            };
            let value = value.checked_neg()?;
            self.next += 1;
            return Some(SqlExpr::Int(value));
        }
        let token = self.tokens.get(self.next)?.clone();
        self.next += 1;
        let word = match token {
            Token::Quoted(name) => return Some(SqlExpr::Column(name)),
            Token::Text(text) => return Some(SqlExpr::Text(text)),
            Token::Int(value) => return Some(SqlExpr::Int(value)),
            Token::Symbol(_) => return None,
            Token::Word(word) => word,
        };
        if self.eat("(").is_some() {
            return self.call(&word);
        }
        match word.as_str() {
            "true" => Some(SqlExpr::Bool(true)),
            "false" => Some(SqlExpr::Bool(false)),
            // PostgreSQL quotes a column named like one of its keywords.
            "null" | "and" | "or" | "not" | "is" | "in" | "any" | "all" | "array" | "case"
            | "current_date" | "current_timestamp" | "current_time" | "current_user"
            | "session_user" | "localtimestamp" | "localtime" => None,
            _ => Some(SqlExpr::Column(word)),
        }
    }

    fn call(&mut self, function: &str) -> Option<SqlExpr> {
        let mut args = Vec::new();
        if self.eat(")").is_none() {
            loop {
                args.push(self.nested(Self::or)?);
                if self.eat(")").is_some() {
                    break;
                }
                self.eat(",")?;
            }
        }
        match (function, args.len()) {
            ("now", 0) => Some(SqlExpr::Now),
            ("lower", 1) => Some(SqlExpr::Lower(Box::new(args.remove(0)))),
            ("coalesce", 2..) => Some(SqlExpr::Coalesce(args)),
            _ => None,
        }
    }

    /// A type's name, after `::`. `None` for one a schema's literals
    /// cannot have.
    fn cast(&mut self) -> Option<Cast> {
        let mut token = self.tokens.get(self.next)?.clone();
        self.next += 1;
        let mut schema = None;
        while self.eat(".").is_some() {
            schema = Some(token);
            token = self.tokens.get(self.next)?.clone();
            self.next += 1;
        }
        // PostgreSQL's own types are in `pg_catalog`, `citext` anywhere.
        let named = |name: &str| match &schema {
            Some(Token::Word(schema) | Token::Quoted(schema)) => {
                Cast::Named(format!("{}.{}", quoted_name(schema), quoted_name(name)))
            }
            _ => Cast::Named(quoted_name(name)),
        };
        let own = |schema: &Token| matches!(schema, Token::Word(s) if s == "pg_catalog");
        let word = match token {
            Token::Quoted(name) => return Some(named(&name)),
            Token::Word(word) => word,
            _ => return None,
        };
        if word != "citext" && schema.as_ref().is_some_and(|schema| !own(schema)) {
            return Some(named(&word));
        }
        let cast = match word.as_str() {
            "citext" => Cast::Text("citext"),
            "text" => Cast::Text("text"),
            "bpchar" => Cast::Char,
            "varchar" => Cast::Text("character varying"),
            "character" => {
                self.eat_words(&["varying"])?;
                Cast::Text("character varying")
            }
            "smallint" | "int2" => Cast::Number("smallint"),
            "integer" | "int" | "int4" => Cast::Number("integer"),
            "bigint" | "int8" => Cast::Number("bigint"),
            "numeric" | "decimal" => Cast::Number("numeric"),
            "real" | "float4" => Cast::Number("real"),
            "float8" => Cast::Number("double precision"),
            "timestamptz" => Cast::Moment("timestamp with time zone"),
            "double" => {
                self.eat_words(&["precision"])?;
                Cast::Number("double precision")
            }
            "timestamp" if self.eat_words(&["with", "time", "zone"]).is_some() => {
                Cast::Moment("timestamp with time zone")
            }
            "timestamp" => {
                self.eat_words(&["without", "time", "zone"])?;
                Cast::Moment("timestamp without time zone")
            }
            // `char` cuts a longer text.
            "char" | "bool" | "timetz" | "varbit" | "interval" | "date" | "time" | "uuid"
            | "json" | "jsonb" | "bytea" | "boolean" | "bit" | "inet" | "cidr" | "money"
            | "oid" | "name" | "regclass" | "tsvector" | "tsquery" | "xml" | "point" => {
                return None;
            }
            name => Cast::Named(quoted_name(name)),
        };
        // `character varying(20)` cuts a longer text.
        if matches!(self.tokens.get(self.next), Some(Token::Symbol("("))) {
            return None;
        }
        Some(cast)
    }
}

fn quoted_name(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `value` cast. `None` for a cast no condition of a schema has.
fn cast_value(value: SqlExpr, cast: Cast) -> Option<SqlExpr> {
    let (value, name) = match (value, cast) {
        // `'-1'::integer`
        (SqlExpr::Text(text), Cast::Number(name)) => (SqlExpr::Int(text.parse().ok()?), name),
        (value @ SqlExpr::Text(_), Cast::Named(name)) => {
            return Some(SqlExpr::Cast(Box::new(value), name));
        }
        (SqlExpr::Bool(_), _) | (_, Cast::Named(_)) => return None,
        (SqlExpr::Text(_), Cast::Moment(_)) => return None,
        (SqlExpr::Int(_), Cast::Text(_) | Cast::Char | Cast::Moment(_)) => return None,
        (value, Cast::Text(name) | Cast::Number(name) | Cast::Moment(name)) => (value, name),
        (value, Cast::Char) => (value, "bpchar"),
    };
    Some(SqlExpr::Cast(Box::new(value), name.to_string()))
}

/// A string literal, a quoted name or a word of `sql`, and where it is.
enum Piece {
    Text(String),
    Name(String),
}

fn pieces(sql: &str) -> Vec<(Piece, std::ops::Range<usize>)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(c) = sql[at..].chars().next() {
        let rest = &sql[at..];
        let length = match c {
            '\'' | '"' => {
                let Some((content, after)) = quoted(rest, c) else {
                    break;
                };
                let length = rest.len() - after.len();
                let piece = if c == '"' {
                    Piece::Name(content)
                } else {
                    Piece::Text(content)
                };
                found.push((piece, at..at + length));
                length
            }
            _ if c.is_alphabetic() || c == '_' => {
                let length = rest
                    .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                    .unwrap_or(rest.len());
                let word = rest[..length].to_lowercase();
                found.push((Piece::Name(word), at..at + length));
                length
            }
            _ => c.len_utf8(),
        };
        at += length;
    }
    found
}

/// `sql`, an expression PostgreSQL printed, with the types of `schema` named
/// as they are when it is on the search path: without it.
#[must_use]
pub fn without_schema(sql: &str, schema: &str) -> String {
    let pieces = pieces(sql);
    let mut out = String::new();
    let mut copied = 0;
    for pair in pieces.windows(2) {
        let [(Piece::Name(name), at), (Piece::Name(_), next)] = pair else {
            continue;
        };
        if name == schema && sql[..at.start].ends_with("::") && &sql[at.end..next.start] == "." {
            out.push_str(&sql[copied..at.start]);
            copied = next.start;
        }
    }
    out.push_str(&sql[copied..]);
    out
}

/// Whether a condition that is not read may use one of `columns`.
pub(crate) fn mentions(sql: &str, columns: &std::collections::HashSet<&str>) -> bool {
    let is_column = |piece: &Piece| matches!(piece, Piece::Name(n) if columns.contains(n.as_str()));
    pieces(sql).iter().any(|(piece, _)| is_column(piece))
}

/// A stored condition that is not read, once `rename(type, value)` renames
/// the values of enums (`'Bad'::"Mood"`, `'{Bad,Good}'::"Mood"[]`).
pub(crate) fn with_renamed_literals(
    sql: &str,
    rename: impl Fn(&str, &str) -> Option<String>,
) -> String {
    let pieces = pieces(sql);
    let mut out = String::new();
    let mut copied = 0;
    for (i, (piece, range)) in pieces.iter().enumerate() {
        let Piece::Text(value) = piece else {
            continue;
        };
        // The type's name: the last of `::schema.name`.
        let mut end = range.end;
        let mut name = None;
        let mut parts = 0;
        for (next, own) in &pieces[i + 1..] {
            let joint = if name.is_none() { "::" } else { "." };
            let Piece::Name(part) = next else {
                break;
            };
            if &sql[end..own.start] != joint {
                break;
            }
            name = Some(part);
            parts += 1;
            end = own.end;
        }
        // PostgreSQL names the schema of a type that is not in the one
        // migrated: another enum, whatever its name.
        let new = name.filter(|_| parts == 1).and_then(|name| {
            if sql[end..].starts_with("[]") {
                renamed_elements(value, |value| rename(name, value))
            } else {
                rename(name, value)
            }
        });
        if let Some(new) = new {
            out.push_str(&sql[copied..range.start]);
            out.push_str(&format!("'{}'", new.replace('\'', "''")));
            copied = range.end;
        }
    }
    out.push_str(&sql[copied..]);
    out
}

/// Array literal `text`, its elements renamed. `None` when none is, or it is
/// not a list of plain elements.
fn renamed_elements(text: &str, rename: impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut rest = text.strip_prefix('{')?.strip_suffix('}')?;
    let mut elements = Vec::new();
    let mut any = false;
    loop {
        let mut element = String::new();
        let mut chars = rest.char_indices();
        let mut within = false;
        let mut end = None;
        while let Some((at, c)) = chars.next() {
            match c {
                '"' => within = !within,
                '\\' => element.push(chars.next()?.1),
                ',' if !within => {
                    end = Some(at);
                    break;
                }
                '{' | '}' if !within => return None,
                c => element.push(c),
            }
        }
        let is_null = element.eq_ignore_ascii_case("null") && !rest.starts_with('"');
        let new = if is_null { None } else { rename(&element) };
        any |= new.is_some();
        elements.push(if is_null {
            "NULL".to_string()
        } else {
            crate::diff::quote_array_element(&new.unwrap_or(element))
        });
        match end {
            Some(at) => rest = &rest[at + 1..],
            None => break,
        }
    }
    any.then(|| format!("{{{}}}", elements.join(",")))
}
