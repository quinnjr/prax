//! Reading PostgreSQL's conditions back.

use prax_schema::expr::{BinaryOp, SqlExpr};

/// How deep parentheses may nest, and how many operators may be chained:
/// what is beyond is not read.
const MAX_DEPTH: usize = 256;
const MAX_CHAIN: usize = 1000;

/// Read a condition as PostgreSQL writes it (`pg_get_expr`, or
/// `pg_get_constraintdef` without its `CHECK (...)`). `None` when it uses
/// something a schema cannot declare. Every cast is kept, but for the
/// literals'.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cast {
    Text(&'static str),
    /// `bpchar`, for which spaces at the end are none.
    Char,
    Number(&'static str),
    Moment(&'static str),
    /// A type of the database's own: an enum.
    Named,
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
                let values = self.array()?;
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
        let values = if self.eat("(").is_some() {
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
            if matches!(cast, Cast::Char | Cast::Moment(_)) {
                return None;
            }
        }
        Some(values)
    }

    /// Literals, up to and with `end`.
    fn literals(&mut self, end: &str) -> Option<Vec<SqlExpr>> {
        let mut values = Vec::new();
        loop {
            let value = self.sum()?;
            if !matches!(value, SqlExpr::Text(_) | SqlExpr::Int(_) | SqlExpr::Bool(_)) {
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
        let mut qualified = false;
        while self.eat(".").is_some() {
            qualified = true;
            token = self.tokens.get(self.next)?.clone();
            self.next += 1;
        }
        let word = match token {
            Token::Quoted(_) => return Some(Cast::Named),
            Token::Word(word) => word,
            _ => return None,
        };
        if qualified {
            return Some(Cast::Named);
        }
        let cast = match word.as_str() {
            "text" => Cast::Text("text"),
            "bpchar" => Cast::Char,
            "character" => {
                self.eat_words(&["varying"])?;
                Cast::Text("character varying")
            }
            "smallint" => Cast::Number("smallint"),
            "integer" => Cast::Number("integer"),
            "bigint" => Cast::Number("bigint"),
            "numeric" => Cast::Number("numeric"),
            "real" => Cast::Number("real"),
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
            "interval" | "date" | "time" | "uuid" | "json" | "jsonb" | "bytea" | "boolean"
            | "bit" | "inet" | "cidr" | "money" | "oid" | "name" | "regclass" | "tsvector"
            | "tsquery" | "xml" | "point" => return None,
            _ => Cast::Named,
        };
        // `character varying(20)` cuts a longer text.
        if matches!(self.tokens.get(self.next), Some(Token::Symbol("("))) {
            return None;
        }
        Some(cast)
    }
}

/// `value` cast. A literal is the value it is cast to; another value
/// keeps the cast.
fn cast_value(value: SqlExpr, cast: Cast) -> Option<SqlExpr> {
    let name = match (&value, cast) {
        (SqlExpr::Text(text), Cast::Number(_)) => return text.parse().ok().map(SqlExpr::Int),
        (SqlExpr::Int(_), Cast::Number(_)) | (SqlExpr::Text(_), Cast::Text(_) | Cast::Named) => {
            return Some(value);
        }
        (SqlExpr::Text(text), Cast::Char) => return (!text.ends_with(' ')).then_some(value),
        (SqlExpr::Text(_) | SqlExpr::Int(_) | SqlExpr::Bool(_), _) | (_, Cast::Named) => {
            return None;
        }
        (_, Cast::Text(name) | Cast::Number(name) | Cast::Moment(name)) => name,
        (_, Cast::Char) => "bpchar",
    };
    Some(SqlExpr::Cast(Box::new(value), name.to_string()))
}
