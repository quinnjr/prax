//! Sequences a schema declares: `sequence Name { start = 100 }`.

use serde::{Deserialize, Serialize};

use super::{Attribute, AttributeValue, Documentation, Ident, Span};

/// A sequence of its own, not the one of a serial column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sequence {
    /// Sequence name.
    pub name: Ident,
    /// What it sets, as written (`start = 100`).
    pub properties: Vec<(Ident, AttributeValue)>,
    /// Sequence-level attributes (`@@map`).
    pub attributes: Vec<Attribute>,
    /// Documentation comment.
    pub documentation: Option<Documentation>,
    /// Source location.
    pub span: Span,
    /// Source file this sequence was parsed from (None for single-file path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<crate::loader::SourceId>,
}

/// The type of a sequence's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SequenceType {
    /// `smallint`.
    SmallInt,
    /// `integer`.
    Int,
    /// `bigint`, the default.
    #[default]
    BigInt,
}

impl SequenceType {
    /// Its name in a schema.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SmallInt => "SmallInt",
            Self::Int => "Int",
            Self::BigInt => "BigInt",
        }
    }

    /// Its name in SQL.
    #[must_use]
    pub fn sql(self) -> &'static str {
        match self {
            Self::SmallInt => "smallint",
            Self::Int => "integer",
            Self::BigInt => "bigint",
        }
    }

    /// The type of a schema's or SQL's name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::SmallInt, Self::Int, Self::BigInt]
            .into_iter()
            .find(|t| t.as_str() == name || t.sql() == name)
    }

    /// Its lowest and highest value.
    #[must_use]
    pub fn range(self) -> (i64, i64) {
        match self {
            Self::SmallInt => (i64::from(i16::MIN), i64::from(i16::MAX)),
            Self::Int => (i64::from(i32::MIN), i64::from(i32::MAX)),
            Self::BigInt => (i64::MIN, i64::MAX),
        }
    }
}

/// Everything a sequence sets, what it leaves out as PostgreSQL's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceOptions {
    /// The type of its values.
    pub data_type: SequenceType,
    /// The first value.
    pub start: i64,
    /// What each value adds to the last.
    pub increment: i64,
    /// The lowest value.
    pub min: i64,
    /// The highest value.
    pub max: i64,
    /// How many values a session takes at once.
    pub cache: i64,
    /// Whether it starts again after its last value.
    pub cycle: bool,
}

impl Default for SequenceOptions {
    fn default() -> Self {
        Self::defaults(SequenceType::default(), 1)
    }
}

impl SequenceOptions {
    /// Those of a sequence that sets only its type and increment.
    fn defaults(data_type: SequenceType, increment: i64) -> Self {
        let (lowest, highest) = data_type.range();
        let (min, max) = if increment < 0 {
            (lowest, -1)
        } else {
            (1, highest)
        };
        Self {
            data_type,
            start: if increment < 0 { max } else { min },
            increment,
            min,
            max,
            cache: 1,
            cycle: false,
        }
    }

    /// The properties that set these, without those that are the default.
    #[must_use]
    pub fn properties(&self) -> Vec<(&'static str, AttributeValue)> {
        let default = Self::defaults(self.data_type, self.increment);
        // The first value follows the bounds.
        let start = if self.increment < 0 {
            self.max
        } else {
            self.min
        };
        let int = AttributeValue::Int;
        [
            (
                self.data_type != SequenceType::default(),
                "type",
                AttributeValue::Ident(self.data_type.as_str().into()),
            ),
            (self.start != start, "start", int(self.start)),
            (self.increment != 1, "increment", int(self.increment)),
            (self.min != default.min, "min", int(self.min)),
            (self.max != default.max, "max", int(self.max)),
            (self.cache != 1, "cache", int(self.cache)),
            (self.cycle, "cycle", AttributeValue::Boolean(true)),
        ]
        .into_iter()
        .filter(|(is_set, ..)| *is_set)
        .map(|(_, name, value)| (name, value))
        .collect()
    }
}

impl Sequence {
    /// Create a sequence that sets nothing.
    #[must_use]
    pub fn new(name: Ident, span: Span) -> Self {
        Self {
            name,
            properties: Vec::new(),
            attributes: Vec::new(),
            documentation: None,
            span,
            source_id: None,
        }
    }

    /// The name in the schema.
    #[must_use]
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// The name in the database: its `@@map`, else its name.
    #[must_use]
    pub fn database_name(&self) -> &str {
        self.attributes
            .iter()
            .find(|a| a.is("map"))
            .and_then(|a| a.first_arg())
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| self.name())
    }

    /// Set the documentation.
    #[must_use]
    pub fn with_documentation(mut self, documentation: Documentation) -> Self {
        self.documentation = Some(documentation);
        self
    }

    /// Everything it sets, or what is wrong with it.
    pub fn options(&self) -> Result<SequenceOptions, String> {
        const NAMES: [&str; 7] = ["type", "start", "increment", "min", "max", "cache", "cycle"];
        for (i, (name, _)) in self.properties.iter().enumerate() {
            if !NAMES.contains(&name.as_str()) {
                return Err(format!(
                    "unknown property `{}` (expected {})",
                    name.as_str(),
                    NAMES.join(", ")
                ));
            }
            if self.properties[..i]
                .iter()
                .any(|(n, _)| n.as_str() == name.as_str())
            {
                return Err(format!("`{}` is set twice", name.as_str()));
            }
        }
        let get = |name: &str| {
            let found = self.properties.iter().find(|(n, _)| n.as_str() == name);
            found.map(|(_, value)| value)
        };
        let int = |name: &str| match get(name) {
            None => Ok(None),
            Some(AttributeValue::Int(value)) => Ok(Some(*value)),
            Some(_) => Err(format!("`{name}` must be a whole number")),
        };
        let data_type = match get("type") {
            None => SequenceType::default(),
            Some(AttributeValue::Ident(name)) if SequenceType::from_name(name).is_some() => {
                SequenceType::from_name(name).unwrap_or_default()
            }
            Some(_) => return Err("`type` must be SmallInt, Int or BigInt".to_string()),
        };
        let increment = int("increment")?.unwrap_or(1);
        if increment == 0 {
            return Err("`increment` must not be 0".to_string());
        }
        let mut options = SequenceOptions::defaults(data_type, increment);
        options.min = int("min")?.unwrap_or(options.min);
        options.max = int("max")?.unwrap_or(options.max);
        let (lowest, highest) = data_type.range();
        for (name, value) in [("min", options.min), ("max", options.max)] {
            if value < lowest || value > highest {
                return Err(format!(
                    "`{name}` is out of range for {}",
                    data_type.as_str()
                ));
            }
        }
        if options.min >= options.max {
            return Err("`min` must be less than `max`".to_string());
        }
        let first = if increment < 0 {
            options.max
        } else {
            options.min
        };
        options.start = int("start")?.unwrap_or(first);
        if options.start < options.min || options.start > options.max {
            return Err("`start` must be between `min` and `max`".to_string());
        }
        options.cache = int("cache")?.unwrap_or(1);
        if options.cache < 1 {
            return Err("`cache` must be 1 or more".to_string());
        }
        options.cycle = match get("cycle") {
            None => false,
            Some(AttributeValue::Boolean(value)) => *value,
            Some(_) => return Err("`cycle` must be true or false".to_string()),
        };
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(body: &str) -> Result<SequenceOptions, String> {
        let schema = crate::parse_schema(&format!("sequence S {{\n{body}\n}}\n")).unwrap();
        schema.sequences["S"].options()
    }

    #[test]
    fn what_a_sequence_leaves_out_is_the_databases_default() {
        assert_eq!(options("").unwrap(), SequenceOptions::default());
        let down = options("increment = -2").unwrap();
        assert_eq!((down.min, down.max, down.start), (i64::MIN, -1, -1));
        let small = options("type = SmallInt\nmin = 5").unwrap();
        assert_eq!((small.start, small.max), (5, 32767));
        // What it sets is what is written of it.
        for body in [
            "",
            "increment = -2",
            "type = SmallInt\nmin = 5",
            "cycle = true\nstart = 9",
        ] {
            let set = options(body).unwrap();
            let written: Vec<String> = set
                .properties()
                .iter()
                .map(|(name, value)| match value {
                    AttributeValue::Int(i) => format!("{name} = {i}"),
                    AttributeValue::Boolean(b) => format!("{name} = {b}"),
                    AttributeValue::Ident(i) => format!("{name} = {i}"),
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(options(&written.join("\n")).unwrap(), set, "{written:?}");
        }
    }

    #[test]
    fn a_sequence_postgres_refuses_is_an_error() {
        for (body, message) in [
            ("increment = 0", "must not be 0"),
            ("min = 5\nmax = 5", "less than"),
            ("max = 5\nstart = 6", "between"),
            ("type = Int\nmax = 3000000000", "out of range"),
            ("cache = 0", "1 or more"),
            ("cycle = 1", "true or false"),
            ("start = \"1\"", "whole number"),
            ("start = 1\nstart = 2", "twice"),
            ("first = 1", "unknown property"),
            ("type = Text", "must be SmallInt"),
        ] {
            let error = options(body).unwrap_err();
            assert!(error.contains(message), "{body}: {error}");
        }
    }
}
