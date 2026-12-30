//! Schema parser for `.prax` files.

mod comments;
mod grammar;

use std::path::Path;

use indexmap::IndexMap;
use pest::Parser;
use smol_str::SmolStr;
use tracing::{debug, info};

use crate::ast::*;
use crate::error::{SchemaError, SchemaResult};
use crate::expr::SchemaExpr;

pub use comments::{with_comments_of, without_documentation};
pub use grammar::{PraxParser, Rule};

use crate::ast::{
    MssqlBlockOperation, Policy, PolicyCommand, PolicyType, Server, ServerGroup, ServerProperty,
    ServerPropertyValue,
};

/// Escape a raw value for embedding in a `.prax` string literal (`"..."`).
///
/// Mirrors the grammar's `string_content` rule: only `"` and `\` need
/// escaping. Writers (schema generators, `Display` impls) must use this so
/// arbitrary text — e.g. a MySQL enum value containing a quote — survives a
/// write→parse round-trip instead of producing an unparseable file.
pub fn escape_prax_string(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Unescape the inner content of a `string_literal` (quotes already
/// stripped). Only `\"` → `"` and `\\` → `\` are interpreted; any other
/// `\x` keeps its backslash so schemas written before escape support parse
/// byte-identically.
pub fn unescape_prax_string(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Strip the surrounding double quotes of a `string_literal` pair's text
/// and unescape its content (see [`unescape_prax_string`]).
fn unquote_string_literal(s: &str) -> String {
    unescape_prax_string(&s[1..s.len() - 1])
}

/// Parse a schema from a string.
pub fn parse_schema(input: &str) -> SchemaResult<Schema> {
    debug!(input_len = input.len(), "parse_schema() starting");
    let pairs = PraxParser::parse(Rule::schema, input).map_err(|e| syntax_error(input, &e))?;

    let mut schema = Schema::new();

    // The top-level parse result contains a single "schema" rule - get its inner pairs
    let schema_pair = pairs.into_iter().next().unwrap();

    for pair in schema_pair.into_inner() {
        match pair.as_rule() {
            Rule::model_def => {
                let model = parse_model(pair)?;
                schema.add_model(model);
            }
            Rule::enum_def => {
                let e = parse_enum(pair)?;
                schema.add_enum(e);
            }
            Rule::type_def => {
                let t = parse_composite_type(pair)?;
                schema.add_type(t);
            }
            Rule::view_def => {
                let v = parse_view(pair)?;
                schema.add_view(v);
            }
            Rule::sequence_def => {
                let sequence = parse_sequence(pair)?;
                // A second one of the name replaces it otherwise.
                if schema.sequences.contains_key(sequence.name()) {
                    return Err(SchemaError::duplicate("sequence", sequence.name()));
                }
                schema.add_sequence(sequence);
            }
            Rule::raw_sql_def => {
                let sql = parse_raw_sql(pair)?;
                schema.add_raw_sql(sql);
            }
            Rule::server_group_def => {
                let sg = parse_server_group(pair)?;
                schema.add_server_group(sg);
            }
            Rule::policy_def => {
                let policy = parse_policy(pair)?;
                schema.add_policy(policy);
            }
            Rule::datasource_def => {
                let ds = parse_datasource(pair)?;
                schema.set_datasource(ds);
            }
            Rule::generator_def => {
                let generator = parse_generator(pair)?;
                schema.add_generator(generator);
            }
            Rule::EOI => {}
            _ => {}
        }
    }

    comments::document(&mut schema, input);

    info!(
        models = schema.models.len(),
        enums = schema.enums.len(),
        types = schema.types.len(),
        views = schema.views.len(),
        generators = schema.generators.len(),
        policies = schema.policies.len(),
        "Schema parsed successfully"
    );
    Ok(schema)
}

/// Parse a schema from a file.
pub fn parse_schema_file(path: impl AsRef<Path>) -> SchemaResult<Schema> {
    let path = path.as_ref();
    info!(path = %path.display(), "Loading schema file");
    let content = std::fs::read_to_string(path).map_err(|e| SchemaError::IoError {
        path: path.display().to_string(),
        source: e,
    })?;

    parse_schema(&content)
}

/// Parse a model definition.
fn parse_model(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Model> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name_pair = inner.next().unwrap();
    let name = Ident::new(
        name_pair.as_str(),
        Span::new(name_pair.as_span().start(), name_pair.as_span().end()),
    );

    let mut model = Model::new(name, Span::new(span.start(), span.end()));

    for item in inner {
        match item.as_rule() {
            Rule::field_def => {
                let field = parse_field(item)?;
                model.add_field(field);
            }
            Rule::model_attribute => {
                let attr = parse_attribute(item)?;
                model.attributes.push(attr);
            }
            Rule::model_body_item => {
                // Unwrap the model_body_item to get the actual field_def or model_attribute
                let inner_item = item.into_inner().next().unwrap();
                match inner_item.as_rule() {
                    Rule::field_def => {
                        let field = parse_field(inner_item)?;
                        model.add_field(field);
                    }
                    Rule::model_attribute => {
                        let attr = parse_attribute(inner_item)?;
                        model.attributes.push(attr);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    name_constant_keys(&mut model.attributes, &model.fields);
    Ok(model)
}

/// Read a key `true` or `false` of an index as the constant, where no field
/// has that name. One with an order stays a field, for the validator to
/// refuse.
fn name_constant_keys(attributes: &mut [Attribute], fields: &IndexMap<SmolStr, Field>) {
    let constant = |key: &IndexKey| match key {
        IndexKey::Field(field)
            if field.order().is_default() && !fields.contains_key(&field.name) =>
        {
            match field.name.as_str() {
                "true" => Some(IndexKey::Expr(SchemaExpr::Bool(true))),
                "false" => Some(IndexKey::Expr(SchemaExpr::Bool(false))),
                _ => None,
            }
        }
        _ => None,
    };
    for attr in attributes {
        if !attr.is("index") && !attr.is("unique") {
            continue;
        }
        for arg in &mut attr.args {
            if arg.name.as_ref().is_some_and(|n| n.as_str() != "fields") {
                continue;
            }
            if let Some(mut keys) = arg.value.index_keys()
                && keys.iter().any(|key| constant(key).is_some())
            {
                for key in &mut keys {
                    if let Some(constant) = constant(key) {
                        *key = constant;
                    }
                }
                arg.value = AttributeValue::from_index_keys(keys);
            }
        }
    }
}

/// Parse an enum definition.
fn parse_enum(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Enum> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name_pair = inner.next().unwrap();
    let name = Ident::new(
        name_pair.as_str(),
        Span::new(name_pair.as_span().start(), name_pair.as_span().end()),
    );

    let mut e = Enum::new(name, Span::new(span.start(), span.end()));

    // Where the last item ended, if it was a `@@name` with nothing after.
    let mut bare_attribute_end = None;
    for item in inner {
        let item = if item.as_rule() == Rule::enum_body_item {
            item.into_inner().next().unwrap()
        } else {
            item
        };
        match item.as_rule() {
            Rule::enum_variant => {
                // `@@map legacy_role`: an argument written without its
                // parentheses, or the next variant? A bare name after `@@`
                // in an enum could be either, so it is neither.
                let item_span = item.as_span();
                if let Some(end) = bare_attribute_end.take()
                    && !item_span.get_input()[end..item_span.start()].contains(['\n', '\r'])
                {
                    return Err(block_error(
                        item_span,
                        "a name after a `@@` attribute in an enum is ambiguous: write an \
                         argument in parentheses, `@@name(value)`, or put the variant on its \
                         own line",
                    ));
                }
                let variant = parse_enum_variant(item)?;
                e.add_variant(variant);
            }
            Rule::enum_attribute => {
                // The span may run on over trailing spaces.
                let text = item.as_str().trim_end();
                let end = item.as_span().start() + text.len();
                bare_attribute_end = (!text.contains(['(', '{', ' ', '\t'])).then_some(end);
                let attr = parse_attribute(item)?;
                e.attributes.push(attr);
            }
            _ => {}
        }
    }

    Ok(e)
}

/// Parse an enum variant.
fn parse_enum_variant(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<EnumVariant> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name_pair = inner.next().unwrap();
    let name = Ident::new(
        name_pair.as_str(),
        Span::new(name_pair.as_span().start(), name_pair.as_span().end()),
    );

    let mut variant = EnumVariant::new(name, Span::new(span.start(), span.end()));
    variant.attributes = parse_member_attributes(inner)?;

    Ok(variant)
}

/// Parse a composite type definition.
fn parse_composite_type(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<CompositeType> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name_pair = inner.next().unwrap();
    let name = Ident::new(
        name_pair.as_str(),
        Span::new(name_pair.as_span().start(), name_pair.as_span().end()),
    );

    let mut t = CompositeType::new(name, Span::new(span.start(), span.end()));

    for item in inner {
        if item.as_rule() == Rule::field_def {
            let field = parse_field(item)?;
            t.add_field(field);
        }
    }

    Ok(t)
}

/// Parse a view definition.
fn parse_view(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<View> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name_pair = inner.next().unwrap();
    let name = Ident::new(
        name_pair.as_str(),
        Span::new(name_pair.as_span().start(), name_pair.as_span().end()),
    );

    let mut v = View::new(name, Span::new(span.start(), span.end()));

    for item in inner {
        match item.as_rule() {
            Rule::field_def => {
                let field = parse_field(item)?;
                v.add_field(field);
            }
            Rule::model_attribute => {
                let attr = parse_attribute(item)?;
                v.attributes.push(attr);
            }
            Rule::model_body_item => {
                // Unwrap the model_body_item to get the actual field_def or model_attribute
                let inner_item = item.into_inner().next().unwrap();
                match inner_item.as_rule() {
                    Rule::field_def => {
                        let field = parse_field(inner_item)?;
                        v.add_field(field);
                    }
                    Rule::model_attribute => {
                        let attr = parse_attribute(inner_item)?;
                        v.attributes.push(attr);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    name_constant_keys(&mut v.attributes, &v.fields);
    Ok(v)
}

/// Parse a field definition.
fn parse_field(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Field> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name_pair = inner.next().unwrap();
    let name = Ident::new(
        name_pair.as_str(),
        Span::new(name_pair.as_span().start(), name_pair.as_span().end()),
    );

    let type_pair = inner.next().unwrap();
    let (field_type, modifier) = parse_field_type(type_pair)?;

    let attributes = parse_member_attributes(inner)?;

    Ok(Field::new(
        name,
        field_type,
        modifier,
        attributes,
        Span::new(span.start(), span.end()),
    ))
}

/// Parse a field type with optional modifier.
fn parse_field_type(
    pair: pest::iterators::Pair<'_, Rule>,
) -> SchemaResult<(FieldType, TypeModifier)> {
    let mut type_name = String::new();
    let mut unsupported = None;
    let mut modifier = TypeModifier::Required;

    for item in pair.into_inner() {
        match item.as_rule() {
            Rule::type_name => {
                type_name = item.as_str().to_string();
            }
            Rule::unsupported_type => {
                unsupported = item
                    .into_inner()
                    .find(|p| p.as_rule() == Rule::string_literal)
                    .map(|p| unquote_string_literal(p.as_str()));
            }
            Rule::optional_marker => {
                modifier = if modifier == TypeModifier::List {
                    TypeModifier::OptionalList
                } else {
                    TypeModifier::Optional
                };
            }
            Rule::list_marker => {
                modifier = if modifier == TypeModifier::Optional {
                    TypeModifier::OptionalList
                } else {
                    TypeModifier::List
                };
            }
            _ => {}
        }
    }

    let field_type = if let Some(name) = unsupported {
        FieldType::Unsupported(SmolStr::new(name))
    } else if let Some(scalar) = ScalarType::from_str(&type_name) {
        FieldType::Scalar(scalar)
    } else {
        // Assume it's a reference to a model, enum, or composite type.
        // `Validator::resolve_field_types` (validator.rs) rewrites this to
        // `FieldType::Enum`/`FieldType::Composite` for declared enums and
        // composite types during validation; unknown names are rejected there.
        FieldType::Model(SmolStr::new(&type_name))
    };

    Ok((field_type, modifier))
}

/// A syntax error at `span` for a construct the grammar accepts only so
/// that it can be rejected here with a message that says what to write.
fn block_error(span: pest::Span<'_>, message: &str) -> SchemaError {
    let (line, column) = span.start_pos().line_col();
    SchemaError::syntax(
        span.get_input().to_string(),
        span.start(),
        span.end() - span.start(),
        format!("line {line}, column {column}: {message}"),
    )
}

/// Parse the attributes of a field or enum variant: either inline
/// `@attr`s or a `{ ... }` block of clauses, never both.
fn parse_member_attributes(
    items: pest::iterators::Pairs<'_, Rule>,
) -> SchemaResult<Vec<Attribute>> {
    let mut attributes = vec![];
    for item in items {
        match item.as_rule() {
            Rule::field_attribute => attributes.push(parse_attribute(item)?),
            Rule::clause_block => {
                if !attributes.is_empty() {
                    return Err(block_error(
                        item.as_span(),
                        "attributes are written either inline (`@unique`) or in a `{ ... }` \
                         block, not both: move the inline attributes into the block",
                    ));
                }
                for clause in item.into_inner() {
                    if clause.as_rule() == Rule::clause {
                        let span = clause.as_span();
                        attributes.push(parse_clause(clause, span, true)?);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(attributes)
}

/// Parse an attribute: an inline `@name(args)` or a model-level `@@` clause.
fn parse_attribute(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Attribute> {
    let span = pair.as_span();

    if matches!(pair.as_rule(), Rule::model_attribute | Rule::enum_attribute) {
        // `"@@" ~ clause`, or `@@check(...)` and `@@index(...)`, whose
        // parts sit in the attribute itself. Its span includes the sigil.
        let first = pair.clone().into_inner().next().unwrap();
        if matches!(first.as_rule(), Rule::clause | Rule::enum_clause) {
            return parse_clause(first, span, false);
        }
    }
    parse_clause(pair, span, false)
}

/// What holds of an attribute's arguments however they were written.
/// `item` is where an error points.
fn check_attribute_args(
    name: &str,
    args: &[AttributeArg],
    item: &pest::iterators::Pair<'_, Rule>,
) -> SchemaResult<()> {
    let is_search = |arg: &AttributeArg| matches!(arg.value, AttributeValue::SearchVector(_));
    if name != "generated" && args.iter().any(is_search) {
        return Err(error_at(
            item,
            format!("`tsvector(...)` is allowed only in @generated, not in `{name}`"),
        ));
    }
    // Only an index's column list, not named or `fields:`, has columns
    // with options.
    let is_index = matches!(name, "index" | "unique");
    let is_list =
        |arg: &AttributeArg| is_index && arg.name.as_ref().is_none_or(|n| n.as_str() == "fields");
    if args.iter().any(|arg| match &arg.value {
        AttributeValue::IndexFieldList(_) => !is_list(arg),
        value => nests_index_fields(value),
    }) {
        return Err(error_at(
            item,
            format!(
                "a column with options, `column(sort: Desc)`, is allowed only in the \
                 column list of @@index and @@unique, not in `{name}`"
            ),
        ));
    }
    Ok(())
}

/// SQL in three quotes begins on the next line: trim what `@sql` was given
/// that way. `text` is the arguments as written.
fn trim_sql_args(name: &str, text: &str, args: &mut [AttributeArg]) {
    let text = text.trim_start_matches('(').trim_start();
    if name == "sql" && text.starts_with("\"\"\"") {
        for arg in args {
            if let AttributeValue::String(sql) = &mut arg.value {
                *sql = sql.trim().to_string();
            }
        }
    }
}

/// Parse a clause into the attribute it spells. Arguments come from the
/// clause line first, then from its named-argument block, in order.
///
/// `span` is the attribute's span (a model-level one includes its `@@`).
/// `in_block` is whether the clause sits in a field or variant block, which
/// only changes the wording of the stray-`@` error.
fn parse_clause(
    pair: pest::iterators::Pair<'_, Rule>,
    span: pest::Span<'_>,
    in_block: bool,
) -> SchemaResult<Attribute> {
    let mut name: Option<Ident> = None;
    let mut args: Vec<AttributeArg> = vec![];
    let whole = pair.clone();

    for item in pair.into_inner() {
        match item.as_rule() {
            Rule::at_sigil => {
                return Err(block_error(
                    item.as_span(),
                    if in_block {
                        "an attribute inside a `{ ... }` block is written without `@`: \
                         drop the `@`"
                    } else {
                        "a model-level attribute starts with `@@`, not `@@@`: drop one `@`"
                    },
                ));
            }
            Rule::attribute_name | Rule::check_name | Rule::index_name => {
                name = Some(Ident::new(
                    item.as_str(),
                    Span::new(item.as_span().start(), item.as_span().end()),
                ));
            }
            Rule::bare_args => {
                // `{ id auto }` would otherwise read as `id(auto)`: on the
                // closing brace's line, arguments take parentheses.
                let rest = &item.as_span().get_input()[item.as_span().end()..];
                if in_block && rest.trim_start_matches([' ', '\t']).starts_with('}') {
                    return Err(block_error(
                        item.as_span(),
                        "arguments without parentheses must end their line: put each \
                         attribute of the block on its own line, or write the arguments in `( )`",
                    ));
                }
                let item_span = item.as_span();
                let text = item.as_str();
                args = parse_attribute_args(item)?;
                trim_sql_args(name.as_ref().map_or("", Ident::as_str), text, &mut args);
                // `id auto` on one line: `id(auto)`, or two attributes?
                // A bare name is the one argument that reads either way.
                if let Some(AttributeValue::Ident(value)) = args
                    .iter()
                    .find(|arg| arg.name.is_none() && matches!(arg.value, AttributeValue::Ident(_)))
                    .map(|arg| &arg.value)
                {
                    return Err(block_error(
                        item_span,
                        &format!(
                            "a bare name after an attribute is ambiguous: write `{value}` in \
                             parentheses if it is an argument, or on its own line if it is \
                             another attribute"
                        ),
                    ));
                }
            }
            Rule::attribute_args | Rule::check_args | Rule::index_args => {
                let text = item.as_str();
                args = parse_attribute_args(item)?;
                trim_sql_args(name.as_ref().map_or("", Ident::as_str), text, &mut args);
            }
            Rule::named_block => {
                for entry in item.into_inner() {
                    if entry.as_rule() != Rule::line_arg {
                        continue;
                    }
                    let entry_span = entry.as_span();
                    let arg = parse_attribute_arg(entry)?;
                    let Some(arg_name) = &arg.name else {
                        return Err(block_error(
                            entry_span,
                            "only `key: value` entries are allowed in a named-argument \
                             block: put a positional value on the attribute's own line, \
                             before the `{`",
                        ));
                    };
                    let duplicate = args.iter().any(|a| {
                        a.name
                            .as_ref()
                            .is_some_and(|n| n.as_str() == arg_name.as_str())
                    });
                    if duplicate {
                        return Err(block_error(
                            entry_span,
                            &format!(
                                "argument `{}` is given twice: keep one of them",
                                arg_name.as_str()
                            ),
                        ));
                    }
                    args.push(arg);
                }
            }
            _ => {}
        }
    }

    let name = name.unwrap();
    check_attribute_args(name.as_str(), &args, &whole)?;
    Ok(Attribute::new(
        name,
        args,
        Span::new(span.start(), span.end()),
    ))
}

/// Whether a list or call `value` has an index column list in it.
fn nests_index_fields(value: &AttributeValue) -> bool {
    match value {
        AttributeValue::Array(items) | AttributeValue::Function(_, items) => items
            .iter()
            .any(|i| matches!(i, AttributeValue::IndexFieldList(_)) || nests_index_fields(i)),
        _ => false,
    }
}

/// Parse attribute arguments.
fn parse_attribute_args(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Vec<AttributeArg>> {
    let mut args = vec![];

    for item in pair.into_inner() {
        match item.as_rule() {
            Rule::attribute_arg | Rule::check_arg | Rule::line_arg => {
                args.push(parse_attribute_arg(item)?)
            }
            Rule::index_fields_arg => args.push(parse_attribute_arg(item)?),
            Rule::index_keys => {
                let span = Span::new(item.as_span().start(), item.as_span().end());
                args.push(AttributeArg::positional(parse_attribute_value(item)?, span));
            }
            _ => {}
        }
    }

    Ok(args)
}

/// Parse a single attribute argument.
fn parse_attribute_arg(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<AttributeArg> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let first = inner.next().unwrap();

    // Check if this is a named argument (name: value) or positional
    if let Some(second) = inner.next() {
        // Named argument
        let name = Ident::new(
            first.as_str(),
            Span::new(first.as_span().start(), first.as_span().end()),
        );
        let value = parse_attribute_value(second)?;
        Ok(AttributeArg::named(
            name,
            value,
            Span::new(span.start(), span.end()),
        ))
    } else {
        // Positional argument
        let value = parse_attribute_value(first)?;
        Ok(AttributeArg::positional(
            value,
            Span::new(span.start(), span.end()),
        ))
    }
}

/// Parse an attribute value.
fn parse_attribute_value(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<AttributeValue> {
    match pair.as_rule() {
        Rule::string_literal => {
            let s = pair.as_str();
            // Remove quotes and interpret `\"`/`\\` escapes.
            Ok(AttributeValue::String(unquote_string_literal(s)))
        }
        Rule::multiline_string => {
            let text = pair.as_str();
            Ok(AttributeValue::String(text[3..text.len() - 3].to_string()))
        }
        Rule::number_literal => {
            let s = pair.as_str();
            if s.contains('.') {
                Ok(AttributeValue::Float(s.parse().unwrap()))
            } else {
                let (at, message) = (pair.as_span().start(), "is too large a number");
                let source = pair.as_span().get_input();
                s.parse()
                    .map(AttributeValue::Int)
                    .map_err(|_| SchemaError::syntax(source, at, s.len(), format!("{s} {message}")))
            }
        }
        Rule::boolean_literal => Ok(AttributeValue::Boolean(pair.as_str() == "true")),
        Rule::identifier => Ok(AttributeValue::Ident(SmolStr::new(pair.as_str()))),
        Rule::dotted_identifier => {
            // Represent "rel.field" as a String so callers can split on '.'
            Ok(AttributeValue::String(pair.as_str().to_string()))
        }
        Rule::search_vector => {
            let mut inner = pair.into_inner();
            let language = unquote_string_literal(inner.next().unwrap().as_str());
            let weights = inner
                .map(|weight| {
                    let mut parts = weight.into_inner().map(|p| SmolStr::new(p.as_str()));
                    (parts.next().unwrap(), parts.next().unwrap())
                })
                .collect();
            Ok(AttributeValue::SearchVector(SearchVector {
                language,
                weights,
            }))
        }
        Rule::function_call => {
            let mut inner = pair.into_inner();
            let name = SmolStr::new(inner.next().unwrap().as_str());
            let mut args = vec![];
            for item in inner {
                args.push(parse_attribute_value(item)?);
            }
            Ok(AttributeValue::Function(name, args))
        }
        Rule::field_ref_list => {
            let refs: Vec<SmolStr> = pair
                .into_inner()
                .map(|p| SmolStr::new(p.as_str()))
                .collect();
            Ok(AttributeValue::FieldRefList(refs))
        }
        Rule::index_keys => parse_attribute_value(pair.into_inner().next().unwrap()),
        Rule::index_field_list => {
            let fields: SchemaResult<Vec<_>> = pair.into_inner().map(parse_index_field).collect();
            Ok(AttributeValue::IndexFieldList(fields?))
        }
        Rule::index_key_list => {
            let keys: SchemaResult<Vec<_>> = pair.into_inner().map(parse_index_key).collect();
            Ok(AttributeValue::from_index_keys(keys?))
        }
        Rule::array_literal => {
            let values: Result<Vec<_>, _> = pair.into_inner().map(parse_attribute_value).collect();
            Ok(AttributeValue::Array(values?))
        }
        Rule::expression | Rule::line_expression => parse_expression(&pair).map(Into::into),
        Rule::attribute_value => {
            // Unwrap nested attribute_value
            parse_attribute_value(pair.into_inner().next().unwrap())
        }
        _ => {
            // Fallback: treat as identifier
            Ok(AttributeValue::Ident(SmolStr::new(pair.as_str())))
        }
    }
}

/// Parse a key of an index that is not only columns.
fn parse_index_key(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<IndexKey> {
    let key = pair.into_inner().next().unwrap();
    if key.as_rule() == Rule::index_field {
        return parse_index_field(key).map(IndexKey::Field);
    }
    // `createdAt(Desc)` reads as a call.
    let call = key.as_str().trim().strip_suffix(')');
    if let Some((column, order)) = call.and_then(|call| call.split_once('('))
        && matches!(order.trim().to_ascii_lowercase().as_str(), "asc" | "desc")
        && SchemaExpr::parse(key.as_str()).is_err()
    {
        return Err(error_at(
            &key,
            format!(
                "write the order of column `{column}` as `{column}(sort: {})`, optionally with \
                 `nulls: First` or `nulls: Last`",
                order.trim()
            ),
        ));
    }
    parse_expression(&key).map(IndexKey::Expr)
}

/// Parse a condition, or an index's key.
fn parse_expression(pair: &pest::iterators::Pair<'_, Rule>) -> SchemaResult<SchemaExpr> {
    match SchemaExpr::parse(pair.as_str()) {
        Ok(expr) => Ok(expr),
        Err(error) => {
            let input = pair.get_input();
            let at = pair.as_span().start() + error.offset;
            let position = pest::Position::new(input, at).unwrap_or(pair.as_span().start_pos());
            let error = pest::error::Error::new_from_pos(
                pest::error::ErrorVariant::CustomError {
                    message: error.message,
                },
                position,
            );
            Err(syntax_error(input, &error))
        }
    }
}

/// Parse a column of an index column list, `createdAt(sort: Desc, nulls:
/// Last)`. An unknown option or value, or an option given twice, is an
/// error at it.
fn parse_index_field(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<IndexField> {
    let mut inner = pair.into_inner();
    let mut field = IndexField::asc(inner.next().unwrap().as_str());
    let mut sorted = false;
    for option in inner {
        let error = |message: String| error_at(&option, message);
        let mut parts = option.clone().into_inner();
        let name = parts.next().unwrap().as_str();
        let value = parts.next().unwrap().as_str().trim();
        let repeated = match name {
            "sort" => std::mem::replace(&mut sorted, true),
            "nulls" => field.nulls.is_some(),
            _ => {
                return Err(error(format!(
                    "unknown option `{name}:` of index column `{}` (expected `sort:` or `nulls:`)",
                    field.name
                )));
            }
        };
        if repeated {
            return Err(error(format!(
                "index column `{}` has `{name}:` twice",
                field.name
            )));
        }
        match (name, value.to_ascii_lowercase().as_str()) {
            ("sort", "asc") => field.sort = SortOrder::Asc,
            ("sort", "desc") => field.sort = SortOrder::Desc,
            ("nulls", "first") => field.nulls = Some(NullsOrder::First),
            ("nulls", "last") => field.nulls = Some(NullsOrder::Last),
            _ => {
                let expected = if name == "sort" {
                    "Asc or Desc"
                } else {
                    "First or Last"
                };
                return Err(error(format!(
                    "unknown `{name}: {value}` of index column `{}` (expected {expected})",
                    field.name
                )));
            }
        }
    }
    Ok(field)
}

/// A syntax error at `pair`, whose message names its line as a parse
/// error's does (see [`syntax_error`]).
fn error_at(pair: &pest::iterators::Pair<'_, Rule>, message: String) -> SchemaError {
    let error = pest::error::Error::new_from_span(
        pest::error::ErrorVariant::CustomError { message },
        pair.as_span(),
    );
    syntax_error(pair.get_input(), &error)
}

/// Parse a raw SQL definition.
fn parse_raw_sql(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<RawSql> {
    let mut inner = pair.into_inner();

    let name = inner.next().unwrap().as_str();
    let sql = inner.next().unwrap().as_str();

    // Remove the surrounding double quotes from the name (the grammar token
    // is the quoted string literal, consistent with other string parsing
    // here) and interpret `\"`/`\\` escapes.
    let name = unquote_string_literal(name.trim());

    // Remove triple quotes
    let sql_content = sql
        .trim_start_matches("\"\"\"")
        .trim_end_matches("\"\"\"")
        .trim();

    Ok(RawSql::new(name, sql_content))
}

/// Parse a server group definition.
fn parse_server_group(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<ServerGroup> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name_pair = inner.next().unwrap();
    let name = Ident::new(
        name_pair.as_str(),
        Span::new(name_pair.as_span().start(), name_pair.as_span().end()),
    );

    let mut server_group = ServerGroup::new(name, Span::new(span.start(), span.end()));

    for item in inner {
        match item.as_rule() {
            Rule::server_group_item => {
                // Unwrap the server_group_item to get the actual server_def or model_attribute
                let inner_item = item.into_inner().next().unwrap();
                match inner_item.as_rule() {
                    Rule::server_def => {
                        let server = parse_server(inner_item)?;
                        server_group.add_server(server);
                    }
                    Rule::model_attribute => {
                        let attr = parse_attribute(inner_item)?;
                        server_group.add_attribute(attr);
                    }
                    _ => {}
                }
            }
            Rule::server_def => {
                let server = parse_server(item)?;
                server_group.add_server(server);
            }
            Rule::model_attribute => {
                let attr = parse_attribute(item)?;
                server_group.add_attribute(attr);
            }
            _ => {}
        }
    }

    Ok(server_group)
}

/// Parse a sequence.
fn parse_sequence(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Sequence> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();
    let ident = |pair: &pest::iterators::Pair<'_, Rule>| {
        let span = pair.as_span();
        Ident::new(pair.as_str(), Span::new(span.start(), span.end()))
    };
    let name = ident(&inner.next().unwrap());
    let mut sequence = Sequence::new(name, Span::new(span.start(), span.end()));
    for item in inner.flat_map(|item| item.into_inner()) {
        match item.as_rule() {
            Rule::server_property => {
                let mut parts = item.into_inner();
                let name = ident(&parts.next().unwrap());
                let value = parse_attribute_value(parts.next().unwrap())?;
                sequence.properties.push((name, value));
            }
            Rule::model_attribute => sequence.attributes.push(parse_attribute(item)?),
            _ => {}
        }
    }
    Ok(sequence)
}

/// Parse a server definition within a server group.
fn parse_server(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Server> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name_pair = inner.next().unwrap();
    let name = Ident::new(
        name_pair.as_str(),
        Span::new(name_pair.as_span().start(), name_pair.as_span().end()),
    );

    let mut server = Server::new(name, Span::new(span.start(), span.end()));

    for item in inner {
        if item.as_rule() == Rule::server_property {
            let prop = parse_server_property(item)?;
            server.add_property(prop);
        }
    }

    Ok(server)
}

/// Parse a server property (key = value).
fn parse_server_property(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<ServerProperty> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let key_pair = inner.next().unwrap();
    let key = key_pair.as_str();

    let value_pair = inner.next().unwrap();
    let value = parse_server_property_value(value_pair)?;

    Ok(ServerProperty::new(
        key,
        value,
        Span::new(span.start(), span.end()),
    ))
}

/// Parse a generator definition.
fn parse_generator(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Generator> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name = inner.next().unwrap().as_str();
    let mut generator = Generator::new(name, Span::new(span.start(), span.end()));

    for prop in inner {
        if prop.as_rule() == Rule::datasource_property {
            let mut prop_inner = prop.into_inner();
            let key = prop_inner.next().unwrap().as_str();
            let value_pair = prop_inner.next().unwrap();

            match key {
                "provider" => {
                    let s = extract_datasource_string(&value_pair);
                    generator.provider = Some(SmolStr::new(s));
                }
                "output" => {
                    let s = extract_datasource_string(&value_pair);
                    generator.output = Some(SmolStr::new(s));
                }
                "generate" => {
                    generator.generate = parse_generator_toggle(&value_pair);
                }
                _ => {
                    let val = parse_generator_value(&value_pair);
                    generator.properties.insert(SmolStr::new(key), val);
                }
            }
        }
    }

    Ok(generator)
}

/// Unwrap one `datasource_value` layer from a pest pair, if present.
///
/// The grammar wraps every datasource/generator value in
/// `datasource_value`; matching on the wrapped pair silently misses
/// every concrete arm, so normalize before matching. Returns `None`
/// only for an empty wrapper, which the grammar cannot produce.
fn unwrap_datasource_value<'a>(
    pair: &'a pest::iterators::Pair<'_, Rule>,
) -> Option<pest::iterators::Pair<'a, Rule>> {
    if pair.as_rule() == Rule::datasource_value {
        pair.clone().into_inner().next()
    } else {
        Some(pair.clone())
    }
}

/// Parse a generator toggle value (bool literal or env() call).
fn parse_generator_toggle(pair: &pest::iterators::Pair<'_, Rule>) -> GeneratorToggle {
    let unwrapped = unwrap_datasource_value(pair);
    let pair = unwrapped.as_ref().unwrap_or(pair);
    match pair.as_rule() {
        Rule::env_function => {
            let env_var = pair
                .clone()
                .into_inner()
                .next()
                .map(|p| {
                    let s = p.as_str();
                    SmolStr::new(unquote_string_literal(s))
                })
                .unwrap_or_default();
            GeneratorToggle::Env(env_var)
        }
        _ => {
            let s = pair.as_str().trim().trim_matches('"');
            match s {
                "true" => GeneratorToggle::Literal(true),
                "false" => GeneratorToggle::Literal(false),
                _ => GeneratorToggle::Literal(false),
            }
        }
    }
}

/// Parse an arbitrary generator property value.
fn parse_generator_value(pair: &pest::iterators::Pair<'_, Rule>) -> GeneratorValue {
    let unwrapped = unwrap_datasource_value(pair);
    let pair = unwrapped.as_ref().unwrap_or(pair);
    match pair.as_rule() {
        Rule::env_function => {
            let env_var = pair
                .clone()
                .into_inner()
                .next()
                .map(|p| {
                    let s = p.as_str();
                    SmolStr::new(unquote_string_literal(s))
                })
                .unwrap_or_default();
            GeneratorValue::Env(env_var)
        }
        Rule::string_literal => {
            let s = pair.as_str();
            GeneratorValue::String(SmolStr::new(unquote_string_literal(s)))
        }
        _ => {
            let s = pair.as_str().trim().trim_matches('"');
            match s {
                "true" => GeneratorValue::Bool(true),
                "false" => GeneratorValue::Bool(false),
                _ => GeneratorValue::Ident(SmolStr::new(s)),
            }
        }
    }
}

/// Parse a datasource definition.
fn parse_datasource(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Datasource> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    let name_pair = inner.next().unwrap();
    let name = name_pair.as_str();

    let mut datasource = Datasource::new(
        name,
        DatabaseProvider::PostgreSQL,
        Span::new(span.start(), span.end()),
    );

    for prop in inner {
        if prop.as_rule() == Rule::datasource_property {
            let mut prop_inner = prop.into_inner();
            let key = prop_inner.next().unwrap().as_str();
            let value_pair = prop_inner.next().unwrap();

            // The grammar wraps every value in `datasource_value`, so
            // unwrap it before matching or the `url`/`extensions` arms
            // below never fire and the values are silently dropped.
            let value_pair = match unwrap_datasource_value(&value_pair) {
                Some(inner) => inner,
                None => {
                    return Err(SchemaError::ConfigError {
                        message: format!("datasource property `{key}` has an empty value"),
                    });
                }
            };

            match key {
                "provider" => {
                    let provider_str = extract_datasource_string(&value_pair);
                    datasource.provider =
                        DatabaseProvider::from_str(&provider_str).ok_or_else(|| {
                            SchemaError::ConfigError {
                                message: format!(
                                    "datasource `{}`: unknown provider {}; it must be one of {}",
                                    datasource.name,
                                    value_pair.as_str(),
                                    DatabaseProvider::accepted_names()
                                ),
                            }
                        })?;
                }
                "url" => {
                    match value_pair.as_rule() {
                        Rule::env_function => {
                            // env("DATABASE_URL")
                            let env_var = value_pair
                                .into_inner()
                                .next()
                                .map(|p| {
                                    let s = p.as_str();
                                    unquote_string_literal(s)
                                })
                                .unwrap_or_default();
                            datasource.url_env = Some(SmolStr::new(env_var));
                        }
                        Rule::string_literal => {
                            let s = value_pair.as_str();
                            let url = unquote_string_literal(s);
                            datasource.url = Some(SmolStr::new(url));
                        }
                        _ => {
                            return Err(SchemaError::ConfigError {
                                message: format!(
                                    "datasource property `url` must be a string literal or env(...) reference, found `{}`",
                                    value_pair.as_str()
                                ),
                            });
                        }
                    }
                }
                "extensions" => {
                    if value_pair.as_rule() == Rule::extension_array {
                        for ext_item in value_pair.into_inner() {
                            if ext_item.as_rule() == Rule::extension_item {
                                let ext = parse_extension_item(
                                    ext_item,
                                    Span::new(span.start(), span.end()),
                                )?;
                                datasource.add_extension(ext);
                            }
                        }
                    } else {
                        return Err(SchemaError::ConfigError {
                            message: format!(
                                "datasource property `extensions` must be an array, found `{}`",
                                value_pair.as_str()
                            ),
                        });
                    }
                }
                _ => {
                    // Store as additional property
                    let value_str = extract_datasource_string(&value_pair);
                    datasource.add_property(key, value_str);
                }
            }
        }
    }

    Ok(datasource)
}

/// A pest error as a [`SchemaError::SyntaxError`] whose message names the
/// line and column (1-based) and what was expected there, with a hint for
/// an extension name written with a `-` (`uuid-ossp` is `uuid_ossp`).
fn syntax_error(input: &str, error: &pest::error::Error<Rule>) -> SchemaError {
    use pest::error::{InputLocation, LineColLocation};

    let (line, column) = match error.line_col {
        LineColLocation::Pos(at) | LineColLocation::Span(at, _) => at,
    };
    let offset = match error.location {
        InputLocation::Pos(at) | InputLocation::Span((at, _)) => at,
    };
    let text = error.line().trim();
    let mut message = format!(
        "line {line}, column {column}: {} (in `{text}`)",
        error.variant.message()
    );
    if text.starts_with("extensions") && text.contains('-') {
        message.push_str(
            "; an extension name is an identifier: write `-` as `_` (e.g. `uuid_ossp` for \
             uuid-ossp)",
        );
    }
    let len = usize::from(offset < input.len());
    SchemaError::syntax(input.to_string(), offset, len, message)
}

/// Parse an extension item from the extensions array.
fn parse_extension_item(
    pair: pest::iterators::Pair<'_, Rule>,
    span: Span,
) -> SchemaResult<PostgresExtension> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str();
    let mut ext = PostgresExtension::new(name, span);

    // Check for extension args like (schema: "public", version: "0.5.0")
    if let Some(args_pair) = inner.next()
        && args_pair.as_rule() == Rule::extension_args
    {
        for arg in args_pair.into_inner() {
            if arg.as_rule() == Rule::extension_arg {
                let mut arg_inner = arg.into_inner();
                let arg_key = arg_inner.next().unwrap().as_str();
                let arg_value_pair = arg_inner.next().unwrap();
                let arg_value = {
                    let s = arg_value_pair.as_str();
                    unquote_string_literal(s)
                };

                match arg_key {
                    "schema" => {
                        ext = ext.with_schema(arg_value);
                    }
                    "version" => {
                        // The version is interpolated into `VERSION '...'`
                        // SQL, so restrict its charset at the trust
                        // boundary instead of emitting an injection
                        // primitive downstream.
                        if arg_value.is_empty()
                            || !arg_value.chars().all(|c| {
                                c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'
                            })
                        {
                            return Err(SchemaError::ConfigError {
                                message: format!(
                                    "extension version must match [A-Za-z0-9._-]+, found `{arg_value}`"
                                ),
                            });
                        }
                        ext = ext.with_version(arg_value);
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(ext)
}

/// Extract a string value from a datasource property value.
fn extract_datasource_string(pair: &pest::iterators::Pair<'_, Rule>) -> String {
    match pair.as_rule() {
        Rule::string_literal => {
            let s = pair.as_str();
            unquote_string_literal(s)
        }
        Rule::identifier => pair.as_str().to_string(),
        Rule::datasource_value => match unwrap_datasource_value(pair) {
            Some(inner) => extract_datasource_string(&inner),
            None => pair.as_str().to_string(),
        },
        _ => pair.as_str().to_string(),
    }
}

/// Extract a string value from a pest pair, handling nesting.
fn extract_string_from_arg(pair: pest::iterators::Pair<'_, Rule>) -> String {
    match pair.as_rule() {
        Rule::string_literal => {
            let s = pair.as_str();
            unquote_string_literal(s)
        }
        Rule::multiline_string => {
            let s = pair.as_str();
            s[3..s.len() - 3].to_string()
        }
        Rule::attribute_value => {
            // Unwrap nested attribute_value
            if let Some(inner) = pair.into_inner().next() {
                extract_string_from_arg(inner)
            } else {
                String::new()
            }
        }
        _ => pair.as_str().to_string(),
    }
}

/// Parse a server property value.
fn parse_server_property_value(
    pair: pest::iterators::Pair<'_, Rule>,
) -> SchemaResult<ServerPropertyValue> {
    match pair.as_rule() {
        Rule::string_literal => {
            let s = pair.as_str();
            // Remove quotes and interpret `\"`/`\\` escapes.
            Ok(ServerPropertyValue::String(unquote_string_literal(s)))
        }
        Rule::multiline_string => {
            let s = pair.as_str();
            Ok(ServerPropertyValue::String(s[3..s.len() - 3].to_string()))
        }
        Rule::number_literal => {
            let s = pair.as_str();
            Ok(ServerPropertyValue::Number(s.parse().unwrap_or(0.0)))
        }
        Rule::boolean_literal => Ok(ServerPropertyValue::Boolean(pair.as_str() == "true")),
        Rule::identifier => Ok(ServerPropertyValue::Identifier(pair.as_str().to_string())),
        Rule::function_call => {
            // Handle env("VAR") and other function calls
            let source = pair.as_str();
            let mut inner = pair.into_inner();
            let func_name = inner.next().unwrap().as_str();
            if func_name == "env"
                && let Some(arg) = inner.next()
            {
                let var_name = extract_string_from_arg(arg);
                return Ok(ServerPropertyValue::EnvVar(var_name));
            }
            // Any other call is kept as written, arguments included, so
            // that it can be written back.
            Ok(ServerPropertyValue::Identifier(source.to_string()))
        }
        Rule::array_literal => {
            let values: Result<Vec<_>, _> =
                pair.into_inner().map(parse_server_property_value).collect();
            Ok(ServerPropertyValue::Array(values?))
        }
        Rule::attribute_value => {
            // Unwrap nested attribute_value
            parse_server_property_value(pair.into_inner().next().unwrap())
        }
        _ => {
            // Fallback: treat as identifier
            Ok(ServerPropertyValue::Identifier(pair.as_str().to_string()))
        }
    }
}

/// Parse a PostgreSQL Row-Level Security policy definition.
fn parse_policy(pair: pest::iterators::Pair<'_, Rule>) -> SchemaResult<Policy> {
    let span = pair.as_span();
    let mut inner = pair.into_inner();

    // First identifier is the policy name
    let name_pair = inner.next().unwrap();
    let name = Ident::new(
        name_pair.as_str(),
        Span::new(name_pair.as_span().start(), name_pair.as_span().end()),
    );

    // Second identifier is the table name
    let table_pair = inner.next().unwrap();
    let table = Ident::new(
        table_pair.as_str(),
        Span::new(table_pair.as_span().start(), table_pair.as_span().end()),
    );

    let mut policy = Policy::new(name, table, Span::new(span.start(), span.end()));
    // Reset commands to empty - will be set by 'for' clause if present
    policy.commands = vec![];

    for item in inner {
        match item.as_rule() {
            Rule::policy_item => {
                let inner_item = item.into_inner().next().unwrap();
                parse_policy_item(&mut policy, inner_item)?;
            }
            Rule::policy_for
            | Rule::policy_to
            | Rule::policy_as
            | Rule::policy_using
            | Rule::policy_check => {
                parse_policy_item(&mut policy, item)?;
            }
            _ => {}
        }
    }

    // Default to ALL if no commands specified
    if policy.commands.is_empty() {
        policy.commands.push(PolicyCommand::All);
    }

    Ok(policy)
}

/// Parse a single policy item (for, to, as, using, check, mssqlSchema, mssqlBlock).
fn parse_policy_item(
    policy: &mut Policy,
    pair: pest::iterators::Pair<'_, Rule>,
) -> SchemaResult<()> {
    match pair.as_rule() {
        Rule::policy_for => {
            let inner = pair.into_inner().next().unwrap();
            match inner.as_rule() {
                Rule::policy_command => {
                    if let Some(cmd) = PolicyCommand::from_str(inner.as_str()) {
                        policy.add_command(cmd);
                    }
                }
                Rule::policy_command_list => {
                    for cmd_pair in inner.into_inner() {
                        if cmd_pair.as_rule() == Rule::policy_command
                            && let Some(cmd) = PolicyCommand::from_str(cmd_pair.as_str())
                        {
                            policy.add_command(cmd);
                        }
                    }
                }
                _ => {}
            }
        }
        Rule::policy_to => {
            let inner = pair.into_inner().next().unwrap();
            match inner.as_rule() {
                Rule::identifier => {
                    policy.add_role(inner.as_str());
                }
                Rule::policy_role_list => {
                    for role_pair in inner.into_inner() {
                        if role_pair.as_rule() == Rule::identifier {
                            policy.add_role(role_pair.as_str());
                        }
                    }
                }
                _ => {}
            }
        }
        Rule::policy_as => {
            let inner = pair.into_inner().next().unwrap();
            if inner.as_rule() == Rule::policy_type
                && let Some(policy_type) = PolicyType::from_str(inner.as_str())
            {
                policy.policy_type = policy_type;
            }
        }
        Rule::policy_using => {
            let inner = pair.into_inner().next().unwrap();
            let expr = extract_policy_expression(&inner);
            policy.using_expr = Some(expr);
        }
        Rule::policy_check => {
            let inner = pair.into_inner().next().unwrap();
            let expr = extract_policy_expression(&inner);
            policy.check_expr = Some(expr);
        }
        Rule::policy_mssql_schema => {
            let inner = pair.into_inner().next().unwrap();
            if inner.as_rule() == Rule::string_literal {
                let s = inner.as_str();
                let schema = unquote_string_literal(s); // Remove quotes
                policy.mssql_schema = Some(SmolStr::new(schema));
            }
        }
        Rule::policy_mssql_block => {
            let inner = pair.into_inner().next().unwrap();
            match inner.as_rule() {
                Rule::mssql_block_op => {
                    if let Some(op) = MssqlBlockOperation::from_str(inner.as_str()) {
                        policy.add_mssql_block_operation(op);
                    }
                }
                Rule::mssql_block_op_list => {
                    for op_pair in inner.into_inner() {
                        if op_pair.as_rule() == Rule::mssql_block_op
                            && let Some(op) = MssqlBlockOperation::from_str(op_pair.as_str())
                        {
                            policy.add_mssql_block_operation(op);
                        }
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    Ok(())
}

/// Extract the expression from a string literal or multiline string.
fn extract_policy_expression(pair: &pest::iterators::Pair<'_, Rule>) -> String {
    let s = pair.as_str();
    match pair.as_rule() {
        Rule::multiline_string => {
            // Remove triple quotes
            s.trim_start_matches("\"\"\"")
                .trim_end_matches("\"\"\"")
                .trim()
                .to_string()
        }
        Rule::string_literal => {
            // Remove quotes and interpret `\"`/`\\` escapes.
            unquote_string_literal(s)
        }
        _ => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ==================== Basic Model Parsing ====================

    #[test]
    fn test_parse_simple_model() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int    @id @auto
                email String @unique
                name  String?
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.models.len(), 1);
        let user = schema.get_model("User").unwrap();
        assert_eq!(user.fields.len(), 3);
        assert!(user.get_field("id").unwrap().is_id());
        assert!(user.get_field("email").unwrap().is_unique());
        assert!(user.get_field("name").unwrap().is_optional());
    }

    #[test]
    fn test_parse_model_name() {
        let schema = parse_schema(
            r#"
            model BlogPost {
                id Int @id
            }
        "#,
        )
        .unwrap();

        assert!(schema.get_model("BlogPost").is_some());
    }

    #[test]
    fn test_parse_multiple_models() {
        let schema = parse_schema(
            r#"
            model User {
                id Int @id
            }

            model Post {
                id Int @id
            }

            model Comment {
                id Int @id
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.models.len(), 3);
        assert!(schema.get_model("User").is_some());
        assert!(schema.get_model("Post").is_some());
        assert!(schema.get_model("Comment").is_some());
    }

    // ==================== Field Type Parsing ====================

    #[test]
    fn test_parse_all_scalar_types() {
        let schema = parse_schema(
            r#"
            model AllTypes {
                id       Int      @id
                big      BigInt
                float_f  Float
                decimal  Decimal
                str      String
                bool     Boolean
                datetime DateTime
                date     Date
                time     Time
                json     Json
                bytes    Bytes
                uuid     Uuid
                cuid     Cuid
                cuid2    Cuid2
                nanoid   NanoId
                ulid     Ulid
            }
        "#,
        )
        .unwrap();

        let model = schema.get_model("AllTypes").unwrap();
        assert_eq!(model.fields.len(), 16);

        assert!(matches!(
            model.get_field("id").unwrap().field_type,
            FieldType::Scalar(ScalarType::Int)
        ));
        assert!(matches!(
            model.get_field("big").unwrap().field_type,
            FieldType::Scalar(ScalarType::BigInt)
        ));
        assert!(matches!(
            model.get_field("str").unwrap().field_type,
            FieldType::Scalar(ScalarType::String)
        ));
        assert!(matches!(
            model.get_field("bool").unwrap().field_type,
            FieldType::Scalar(ScalarType::Boolean)
        ));
        assert!(matches!(
            model.get_field("datetime").unwrap().field_type,
            FieldType::Scalar(ScalarType::DateTime)
        ));
        assert!(matches!(
            model.get_field("uuid").unwrap().field_type,
            FieldType::Scalar(ScalarType::Uuid)
        ));
        assert!(matches!(
            model.get_field("cuid").unwrap().field_type,
            FieldType::Scalar(ScalarType::Cuid)
        ));
        assert!(matches!(
            model.get_field("cuid2").unwrap().field_type,
            FieldType::Scalar(ScalarType::Cuid2)
        ));
        assert!(matches!(
            model.get_field("nanoid").unwrap().field_type,
            FieldType::Scalar(ScalarType::NanoId)
        ));
        assert!(matches!(
            model.get_field("ulid").unwrap().field_type,
            FieldType::Scalar(ScalarType::Ulid)
        ));
    }

    #[test]
    fn test_parse_optional_field() {
        let schema = parse_schema(
            r#"
            model User {
                id   Int     @id
                bio  String?
                age  Int?
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        assert!(!user.get_field("id").unwrap().is_optional());
        assert!(user.get_field("bio").unwrap().is_optional());
        assert!(user.get_field("age").unwrap().is_optional());
    }

    #[test]
    fn test_parse_list_field() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int      @id
                tags  String[]
                posts Post[]
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        assert!(user.get_field("tags").unwrap().is_list());
        assert!(user.get_field("posts").unwrap().is_list());
    }

    #[test]
    fn test_parse_optional_list_field() {
        let schema = parse_schema(
            r#"
            model User {
                id       Int       @id
                metadata String[]?
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        let metadata = user.get_field("metadata").unwrap();
        assert!(metadata.is_list());
        assert!(metadata.is_optional());
    }

    // ==================== Attribute Parsing ====================

    #[test]
    fn test_parse_id_attribute() {
        let schema = parse_schema(
            r#"
            model User {
                id Int @id
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        assert!(user.get_field("id").unwrap().is_id());
    }

    #[test]
    fn test_parse_unique_attribute() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int    @id
                email String @unique
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        assert!(user.get_field("email").unwrap().is_unique());
    }

    #[test]
    fn test_parse_default_int() {
        let schema = parse_schema(
            r#"
            model Counter {
                id    Int @id
                count Int @default(0)
            }
        "#,
        )
        .unwrap();

        let counter = schema.get_model("Counter").unwrap();
        let count_field = counter.get_field("count").unwrap();
        let attrs = count_field.extract_attributes();
        assert!(attrs.default.is_some());
        assert_eq!(attrs.default.unwrap().as_int(), Some(0));
    }

    #[test]
    fn test_parse_default_string() {
        let schema = parse_schema(
            r#"
            model User {
                id     Int    @id
                status String @default("active")
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        let status = user.get_field("status").unwrap();
        let attrs = status.extract_attributes();
        assert!(attrs.default.is_some());
        assert_eq!(attrs.default.unwrap().as_string(), Some("active"));
    }

    #[test]
    fn test_parse_default_boolean() {
        let schema = parse_schema(
            r#"
            model Post {
                id        Int     @id
                published Boolean @default(false)
            }
        "#,
        )
        .unwrap();

        let post = schema.get_model("Post").unwrap();
        let published = post.get_field("published").unwrap();
        let attrs = published.extract_attributes();
        assert!(attrs.default.is_some());
        assert_eq!(attrs.default.unwrap().as_bool(), Some(false));
    }

    #[test]
    fn test_parse_default_function() {
        let schema = parse_schema(
            r#"
            model User {
                id        Int      @id
                createdAt DateTime @default(now())
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        let created_at = user.get_field("createdAt").unwrap();
        let attrs = created_at.extract_attributes();
        assert!(attrs.default.is_some());
        if let Some(AttributeValue::Function(name, _)) = attrs.default {
            assert_eq!(name.as_str(), "now");
        } else {
            panic!("Expected function default");
        }
    }

    #[test]
    fn test_parse_updated_at_attribute() {
        let schema = parse_schema(
            r#"
            model User {
                id        Int      @id
                updatedAt DateTime @updated_at
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        let updated_at = user.get_field("updatedAt").unwrap();
        let attrs = updated_at.extract_attributes();
        assert!(attrs.is_updated_at);
    }

    #[test]
    fn test_parse_map_attribute() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int    @id
                email String @map("email_address")
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        let email = user.get_field("email").unwrap();
        let attrs = email.extract_attributes();
        assert_eq!(attrs.map, Some("email_address".to_string()));
    }

    #[test]
    fn test_parse_map_attribute_with_escaped_quote() {
        // A `\"` escape inside a string literal must round-trip to a
        // literal `"` — MySQL enum values are arbitrary text and can
        // contain quotes, which `db pull` pins via `@map("...")`.
        let schema = parse_schema(
            r#"
            model Task {
                id     Int    @id
                status String @map("say \"hi\"")
            }
        "#,
        )
        .unwrap();

        let task = schema.get_model("Task").unwrap();
        let status = task.get_field("status").unwrap();
        let attrs = status.extract_attributes();
        assert_eq!(attrs.map, Some("say \"hi\"".to_string()));
    }

    #[test]
    fn test_parse_map_attribute_with_escaped_backslash() {
        let schema = parse_schema(
            r#"
            model Task {
                id     Int    @id
                status String @map("a\\b")
            }
        "#,
        )
        .unwrap();

        let task = schema.get_model("Task").unwrap();
        let status = task.get_field("status").unwrap();
        let attrs = status.extract_attributes();
        assert_eq!(attrs.map, Some("a\\b".to_string()));
    }

    #[test]
    fn test_parse_map_attribute_with_unrecognized_escape_stays_literal() {
        // Only `\"` and `\\` are escapes; any other `\x` keeps its
        // backslash so schemas written before escape support parse
        // byte-identically.
        let schema = parse_schema(
            r#"
            model Task {
                id     Int    @id
                status String @map("a\nb")
            }
        "#,
        )
        .unwrap();

        let task = schema.get_model("Task").unwrap();
        let status = task.get_field("status").unwrap();
        let attrs = status.extract_attributes();
        assert_eq!(attrs.map, Some("a\\nb".to_string()));
    }

    #[test]
    fn test_escape_unescape_prax_string_round_trips() {
        for raw in ["plain", "say \"hi\"", "a\\b", "\\\"both\\\"", "trailing\\"] {
            assert_eq!(unescape_prax_string(&escape_prax_string(raw)), raw);
        }
        // Unrecognized escapes keep their backslash (pre-escape files).
        assert_eq!(unescape_prax_string("a\\nb"), "a\\nb");
        assert_eq!(escape_prax_string("say \"hi\""), "say \\\"hi\\\"");
    }

    #[test]
    fn test_parse_multiple_attributes() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int    @id @auto
                email String @unique @index
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        let id = user.get_field("id").unwrap();
        let email = user.get_field("email").unwrap();

        let id_attrs = id.extract_attributes();
        assert!(id_attrs.is_id);
        assert!(id_attrs.is_auto);

        let email_attrs = email.extract_attributes();
        assert!(email_attrs.is_unique);
        assert!(email_attrs.is_indexed);
    }

    // ==================== Model Attribute Parsing ====================

    #[test]
    fn test_parse_model_map_attribute() {
        let schema = parse_schema(
            r#"
            model User {
                id Int @id

                @@map("app_users")
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        assert_eq!(user.table_name(), "app_users");
    }

    #[test]
    fn test_parse_model_index_attribute() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int    @id
                email String
                name  String

                @@index([email, name])
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        assert!(user.has_attribute("index"));
    }

    #[test]
    fn test_parse_composite_primary_key() {
        let schema = parse_schema(
            r#"
            model PostTag {
                postId Int
                tagId  Int

                @@id([postId, tagId])
            }
        "#,
        )
        .unwrap();

        let post_tag = schema.get_model("PostTag").unwrap();
        assert!(post_tag.has_attribute("id"));
    }

    // ==================== Enum Parsing ====================

    #[test]
    fn test_parse_enum() {
        let schema = parse_schema(
            r#"
            enum Role {
                User
                Admin
                Moderator
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.enums.len(), 1);
        let role = schema.get_enum("Role").unwrap();
        assert_eq!(role.variants.len(), 3);
    }

    #[test]
    fn test_parse_enum_variant_names() {
        let schema = parse_schema(
            r#"
            enum Status {
                Pending
                Active
                Completed
                Cancelled
            }
        "#,
        )
        .unwrap();

        let status = schema.get_enum("Status").unwrap();
        assert!(status.get_variant("Pending").is_some());
        assert!(status.get_variant("Active").is_some());
        assert!(status.get_variant("Completed").is_some());
        assert!(status.get_variant("Cancelled").is_some());
    }

    #[test]
    fn test_parse_enum_with_map() {
        let schema = parse_schema(
            r#"
            enum Role {
                User  @map("USER")
                Admin @map("ADMINISTRATOR")
            }
        "#,
        )
        .unwrap();

        let role = schema.get_enum("Role").unwrap();
        let user_variant = role.get_variant("User").unwrap();
        assert_eq!(user_variant.db_value(), "USER");

        let admin_variant = role.get_variant("Admin").unwrap();
        assert_eq!(admin_variant.db_value(), "ADMINISTRATOR");
    }

    // ==================== Relation Parsing ====================

    #[test]
    fn test_parse_one_to_many_relation() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int    @id
                posts Post[]
            }

            model Post {
                id       Int  @id
                authorId Int
                author   User @relation(fields: [authorId], references: [id])
            }
        "#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        let post = schema.get_model("Post").unwrap();

        assert!(user.get_field("posts").unwrap().is_list());
        assert!(post.get_field("author").unwrap().is_relation());
    }

    /// A type prax cannot map is written `Unsupported("...")`, with the
    /// database's name for it (escapes allowed), optional or a list; a
    /// model named `Unsupported` is still a model reference.
    #[test]
    fn test_parse_unsupported_type() {
        let schema = parse_schema(
            r#"
            model Event {
                id      Int @id
                during  Unsupported("tstzrange")?
                spans   Unsupported("int4range")[]
                odd     Unsupported("a \"q\" type")
                other   Unsupported
            }
            model Unsupported {
                id Int @id
            }
        "#,
        )
        .unwrap();
        let event = schema.get_model("Event").unwrap();
        let field = |name: &str| event.get_field(name).unwrap();
        assert_eq!(
            field("during").field_type,
            FieldType::Unsupported("tstzrange".into())
        );
        assert!(field("during").is_optional());
        assert_eq!(
            field("spans").field_type,
            FieldType::Unsupported("int4range".into())
        );
        assert!(field("spans").is_list());
        assert_eq!(
            field("odd").field_type,
            FieldType::Unsupported("a \"q\" type".into())
        );
        assert_eq!(
            field("other").field_type,
            FieldType::Model("Unsupported".into())
        );
    }

    #[test]
    fn test_parse_relation_with_actions() {
        let schema = parse_schema(
            r#"
            model Post {
                id       Int  @id
                authorId Int
                author   User @relation(fields: [authorId], references: [id], onDelete: Cascade, onUpdate: Restrict)
            }

            model User {
                id    Int    @id
                posts Post[]
            }
        "#,
        )
        .unwrap();

        let post = schema.get_model("Post").unwrap();
        let author = post.get_field("author").unwrap();
        let attrs = author.extract_attributes();

        assert!(attrs.relation.is_some());
        let rel = attrs.relation.unwrap();
        assert_eq!(rel.on_delete, Some(ReferentialAction::Cascade));
        assert_eq!(rel.on_update, Some(ReferentialAction::Restrict));
    }

    #[test]
    fn a_search_column_is_sql_over_its_columns() {
        let schema = |args: &str| {
            crate::validate_schema(&format!(
                "model Page {{\n  id Int @id\n  title String @map(\"page_title\")\n  tags String[]\n  \
                 body String?\n  search String? @db.TsVector @generated({args})\n}}\n"
            ))
        };
        let good = "tsvector(language: \"english\", weights: { title: A, body: B })";
        let good = schema(good).unwrap();
        let page = &good.models["Page"];
        let generated = page.generated(&page.fields["search"]).unwrap();
        assert_eq!(
            generated.expression,
            "setweight(to_tsvector('english'::regconfig, coalesce(\"page_title\", '')), 'A') || \
             setweight(to_tsvector('english'::regconfig, coalesce(\"body\", '')), 'B')"
        );
        assert!(generated.stored);
        for (args, message) in [
            (
                "tsvector(language: \"english\", weights: { nothing: A })",
                "nothing",
            ),
            (
                "tsvector(language: \"english\", weights: { title: E })",
                "A, B, C or D",
            ),
            (
                "tsvector(language: \"english\", weights: { tags: A })",
                "text",
            ),
            (
                "tsvector(language: \"english\", weights: { search: A })",
                "itself",
            ),
            (
                "tsvector(language: \"\", weights: { title: A })",
                "language",
            ),
        ] {
            let error = format!("{:?}", schema(args).unwrap_err());
            assert!(error.contains(message), "{args}: {error}");
        }
    }

    // ==================== Documentation Parsing ====================

    #[test]
    fn a_text_in_three_quotes_is_as_written() {
        let schema = parse_schema(
            "model A {\n  id Int @id\n  a String @default(\"\"\"  a \"b\" \"\"\")\n  \
             @@index([a], where: \"\"\"id > 0, 1\"\"\")\n}\n",
        )
        .unwrap();
        let model = &schema.models["A"];
        let default = model.fields["a"].get_attribute("default").unwrap();
        let text = default.first_arg().and_then(|v| v.as_string());
        assert_eq!(text, Some("  a \"b\" "));
        let condition = model.attributes[0]
            .get_arg("where")
            .and_then(|v| v.as_string());
        assert_eq!(condition, Some("id > 0, 1"));
    }

    #[test]
    fn a_number_too_large_is_an_error() {
        let error = parse_schema("sequence S {\n  start = 99999999999999999999\n}\n").unwrap_err();
        assert!(
            error.to_string().contains("99999999999999999999"),
            "{error}"
        );
    }

    /// Each schema the repository shows is one.
    #[test]
    fn the_example_schemas_validate() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut errors = Vec::new();
        for name in [
            "examples/schema.prax",
            "examples/prax/schema.prax",
            "prax/schema.prax",
        ] {
            let schema = parse_schema_file(root.join(name))
                .and_then(|schema| crate::Validator::new().validate(schema));
            errors.extend(schema.err().map(|e| format!("{name}: {e:?}")));
        }
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn a_doc_comment_is_of_what_follows_it() {
        let schema = parse_schema(
            "/// Lost.\n\n/// A user.\n/// Of the app.\nmodel User {\n  /// Its id.\n  id Int @id \
             // key\n  // plain\n  name String\n}\n\n/// Roles.\nenum Role {\n  /// Boss.\n  ADMIN\n  \
             USER\n}\n/// Tickets.\nsequence S {\n}\n/// Mine.\npolicy P on User {\n  for SELECT\n}\n",
        )
        .unwrap();
        let text = |doc: &Option<Documentation>| doc.as_ref().map(|d| d.text.to_string());
        let user = &schema.models["User"];
        assert_eq!(text(&user.documentation).unwrap(), "A user.\nOf the app.");
        assert_eq!(text(&user.fields["id"].documentation).unwrap(), "Its id.");
        assert_eq!(text(&user.fields["name"].documentation), None);
        let role = &schema.enums["Role"];
        assert_eq!(text(&role.documentation).unwrap(), "Roles.");
        assert_eq!(text(&role.variants[0].documentation).unwrap(), "Boss.");
        assert_eq!(text(&role.variants[1].documentation), None);
        assert_eq!(
            text(&schema.sequences["S"].documentation).unwrap(),
            "Tickets."
        );
        assert_eq!(text(&schema.policies[0].documentation).unwrap(), "Mine.");
    }

    #[test]
    fn test_parse_model_documentation() {
        let schema = parse_schema(
            r#"/// Represents a user in the system
model User {
    id Int @id
}"#,
        )
        .unwrap();

        let user = schema.get_model("User").unwrap();
        let doc = user
            .documentation
            .as_ref()
            .expect("the model's documentation");
        assert_eq!(doc.text, "Represents a user in the system");
    }

    #[test]
    fn test_model_attribute_and_field_share_a_line() {
        // A model body never needed a line break between its members.
        let schema = parse_schema(
            "model M { id Int @id @@fulltext name String @@index([name]) tag String }\n\
             view V { total Int @@materialized count Int }\n",
        )
        .unwrap();
        let m = schema.get_model("M").unwrap();
        assert_eq!(m.fields.len(), 3);
        assert_eq!(m.attributes.len(), 2);
        assert!(m.attributes[0].args.is_empty());
        let v = schema.get_view("V").unwrap();
        assert_eq!(v.fields.len(), 2);
        assert_eq!(v.attributes.len(), 1);
    }

    #[test]
    fn test_enum_attribute_does_not_take_the_next_variant() {
        // A bare name after `@@` in an enum is refused, whichever was meant.
        for src in [
            "enum Role { Admin @@deprecated User }",
            "enum Role {\n Admin\n @@deprecated User\n}",
            "enum Role {\n Admin\n @@map legacy_role\n}",
            "enum Role {\n Admin\n @@flag true\n}",
        ] {
            let message = syntax_message(src);
            assert!(message.contains("ambiguous"), "{src}: {message}");
        }
        let e = parse_schema(
            "enum E {\n A\n @@map \"e\"\n @@x key: 1\n @@y(B)\n @@z // c\n C\n @@w() D\n}",
        )
        .unwrap();
        let e = e.get_enum("E").unwrap();
        assert_eq!(e.variants.len(), 3);
        assert_eq!(e.attributes.len(), 5);
    }

    #[test]
    fn test_documentation_stops_at_a_plain_comment() {
        // The documentation of a commented-out item is not the next one's.
        let schema = parse_schema(
            "/// Old.\n// model Old {}\n\nmodel M {\n /// @hidden\n // legacy Boolean\n\n \
             name String\n /// Apart.\n\n at Int\n /// The key.\n id Int @id\n}\n",
        )
        .unwrap();
        let m = schema.get_model("M").unwrap();
        assert!(m.documentation.is_none());
        assert!(m.get_field("name").unwrap().documentation.is_none());
        // Nor is a `///` line with a blank line below it the next item's.
        assert!(m.get_field("at").unwrap().documentation.is_none());
        let doc = m.get_field("id").unwrap().documentation.as_ref().unwrap();
        assert_eq!(doc.text, "The key.");
    }

    #[test]
    fn test_slash_banner_is_not_documentation() {
        let schema =
            parse_schema("// Users\n//////////\nmodel User {\n ////\n id Int @id\n}\n").unwrap();
        let user = schema.get_model("User").unwrap();
        assert!(user.documentation.is_none());
        assert!(user.get_field("id").unwrap().documentation.is_none());
    }

    #[test]
    fn test_bare_name_argument_is_refused() {
        for src in [
            "model M {\n f Int {\n id auto\n }\n}",
            "model M {\n f Int {\n default ACTIVE\n }\n}",
            "model M {\n f Int {\n relation \"R\", other\n }\n}",
            "model M {\n f Int @id\n @@map legacy\n}",
        ] {
            let message = syntax_message(src);
            assert!(message.contains("ambiguous"), "{src}: {message}");
        }
        let attrs = field_shapes(
            "model M {\n f Int {\n default(ACTIVE)\n default now()\n default true\n ops key: Name\n }\n}",
            "f",
        );
        assert_eq!(attrs.len(), 4);
        assert!(attrs.iter().all(|(_, args)| args.len() == 1));
    }

    #[test]
    fn test_block_clauses_are_one_to_a_line() {
        for src in [
            "model M {\n f Int {\n id auto unique\n }\n}",
            "model M {\n f DateTime {\n default now() unique\n }\n}",
            "model M {\n f Int { id unique() }\n}",
        ] {
            assert!(parse_schema(src).is_err(), "{src}");
        }
        let attrs = field_shapes("model M {\n f Int {\n id // key\n\n unique }\n}", "f");
        assert_eq!(attrs.len(), 2);
    }

    #[test]
    fn test_server_property_takes_a_triple_quoted_string() {
        let schema = parse_schema(
            "serverGroup G {\n server s {\n url = \"\"\"postgres://db/app\"\"\"\n \
             password = env(\"\"\"DB_PASSWORD\"\"\")\n }\n}",
        )
        .unwrap();
        let properties = &schema.get_server_group("G").unwrap().servers["s"].properties;
        assert_eq!(
            properties["url"].value,
            ServerPropertyValue::String("postgres://db/app".to_string())
        );
        assert_eq!(
            properties["password"].value,
            ServerPropertyValue::EnvVar("DB_PASSWORD".to_string())
        );
    }

    #[test]
    fn test_server_property_call_keeps_its_arguments() {
        let schema =
            parse_schema("serverGroup G {\n server s {\n weight = calc(2, 3)\n }\n}").unwrap();
        let group = schema.get_server_group("G").unwrap();
        let value = &group.servers["s"].properties["weight"].value;
        assert_eq!(value.to_string(), "calc(2, 3)");
    }

    #[test]
    fn test_checks_and_indexes_read_the_same_in_every_layout() {
        let model = |attrs: &str| {
            let src =
                format!("model M {{\n id Int @id\n email String\n at DateTime?\n\n{attrs}\n}}\n");
            let schema = parse_schema(&src).unwrap_or_else(|e| panic!("{e}\n{src}"));
            shapes(&schema.get_model("M").unwrap().attributes)
        };
        let flat = model(
            " @@check(id >= 1 and at is not null, map: \"c\")\n \
             @@unique([lower(email), at(sort: Desc)], where: at is not null, map: \"u\")\n \
             @@index([id], where: \"at IS NOT NULL\", type: BTree)",
        );
        let blocks = model(
            " @@check(id >= 1 and at is not null) {\n  map: \"c\"\n }\n \
             @@unique([lower(email), at(sort: Desc)]) {\n  where: at is not null\n  \
             map: \"u\"\n }\n @@index [id] {\n  where: \"at IS NOT NULL\"\n  type: BTree\n }",
        );
        let wrapped = model(
            " @@check(\n  id >= 1 and at is not null,\n  map: \"c\",\n )\n \
             @@unique(\n  [\n   lower(email),\n   at(sort: Desc),\n  ],\n  \
             where: at is not null,\n  map: \"u\",\n )\n \
             @@index(\n  [id],\n  where: \"at IS NOT NULL\",\n  type: BTree,\n )",
        );
        assert_eq!(flat, blocks);
        assert_eq!(flat, wrapped);
        assert!(
            matches!(flat[0].1[0].1, AttributeValue::Expr(_)),
            "{flat:?}"
        );
    }

    #[test]
    fn test_attribute_rules_hold_in_a_block() {
        // What `@generated` alone may hold is refused in a clause too.
        let error = parse_schema(
            "model M {\n id Int @id\n s String {\n  default tsvector(language: \"english\", \
             weights: { s: A })\n }\n}\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("only in @generated"), "{error}");
        // SQL in three quotes is trimmed as it is inline.
        let schema =
            parse_schema("model M {\n id Int {\n  id\n  sql \"\"\"\n   a + 1\n  \"\"\"\n }\n}\n")
                .unwrap();
        let sql = schema.get_model("M").unwrap().get_field("id").unwrap();
        let sql = sql.attributes[1].args[0].value.as_string().unwrap();
        assert_eq!(sql, "a + 1");
    }

    #[test]
    fn test_bare_arguments_end_their_line() {
        // Unseparated values are not an argument list.
        assert!(parse_schema("model M {\n id Int {\n map \"a\" \"b\"\n }\n}\n").is_err());
        let schema = parse_schema("model M {\n id Int @id\n @@map \"m\" // named\n}\n").unwrap();
        assert_eq!(schema.get_model("M").unwrap().attributes[0].args.len(), 1);
    }

    #[test]
    fn test_parse_documentation_on_every_kind_of_item() {
        let src = r#"
/// A header, two lines
/// long.
model A {
    /// The key.
    id Int @id   /// not a doc: it trails the field
    name String
    // a plain comment
    /// The slug,
    ///   indented.
    slug String {
        unique
    }
}

/// Second model.
model B {
    id Int @id
}

/// An enum.
enum E {
    /// First.
    X
    Y
}

/// A type.
type T {
    /// Street.
    street String
}

/// A view.
view V {
    /// Total.
    total Int
}

/// A group.
serverGroup G {
    server s {
        url = "postgres://x"
    }
}

/// A policy.
policy P on A {
    using "true"
}
"#;
        let schema = parse_schema(src).unwrap();
        let text = |doc: &Option<Documentation>| doc.as_ref().map(|d| d.text.clone());

        let a = schema.get_model("A").unwrap();
        assert_eq!(
            text(&a.documentation).as_deref(),
            Some("A header, two lines\nlong.")
        );
        assert_eq!(
            text(&a.get_field("id").unwrap().documentation).as_deref(),
            Some("The key.")
        );
        assert_eq!(text(&a.get_field("name").unwrap().documentation), None);
        assert_eq!(
            text(&a.get_field("slug").unwrap().documentation).as_deref(),
            Some("The slug,\n  indented.")
        );
        let slug_doc = a.get_field("slug").unwrap().documentation.as_ref().unwrap();
        assert_eq!(
            &src[slug_doc.span.start..slug_doc.span.end],
            "/// The slug,\n    ///   indented."
        );

        let b = schema.get_model("B").unwrap();
        assert_eq!(text(&b.documentation).as_deref(), Some("Second model."));

        let e = schema.get_enum("E").unwrap();
        assert_eq!(text(&e.documentation).as_deref(), Some("An enum."));
        assert_eq!(
            text(&e.variants[0].documentation).as_deref(),
            Some("First.")
        );
        assert_eq!(text(&e.variants[1].documentation), None);

        let t = schema.get_type("T").unwrap();
        assert_eq!(text(&t.documentation).as_deref(), Some("A type."));
        assert_eq!(
            text(&t.fields["street"].documentation).as_deref(),
            Some("Street.")
        );

        let v = schema.get_view("V").unwrap();
        assert_eq!(text(&v.documentation).as_deref(), Some("A view."));
        assert_eq!(
            text(&v.fields["total"].documentation).as_deref(),
            Some("Total.")
        );

        let g = schema.get_server_group("G").unwrap();
        assert_eq!(text(&g.documentation).as_deref(), Some("A group."));
        assert_eq!(
            text(&schema.policies[0].documentation).as_deref(),
            Some("A policy.")
        );
    }

    // ==================== Complete Schema Parsing ====================

    #[test]
    fn test_parse_complete_schema() {
        let schema = parse_schema(
            r#"
            /// User model
            model User {
                id        Int      @id @auto
                email     String   @unique
                name      String?
                role      Role     @default(User)
                posts     Post[]
                profile   Profile?
                createdAt DateTime @default(now())
                updatedAt DateTime @updated_at

                @@map("users")
                @@index([email])
            }

            model Post {
                id        Int      @id @auto
                title     String
                content   String?
                published Boolean  @default(false)
                authorId  Int
                author    User     @relation(fields: [authorId], references: [id])
                tags      Tag[]
                createdAt DateTime @default(now())

                @@index([authorId])
            }

            model Profile {
                id     Int    @id @auto
                bio    String?
                userId Int    @unique
                user   User   @relation(fields: [userId], references: [id])
            }

            model Tag {
                id    Int    @id @auto
                name  String @unique
                posts Post[]
            }

            enum Role {
                User
                Admin
                Moderator
            }
        "#,
        )
        .unwrap();

        // Verify models
        assert_eq!(schema.models.len(), 4);
        assert!(schema.get_model("User").is_some());
        assert!(schema.get_model("Post").is_some());
        assert!(schema.get_model("Profile").is_some());
        assert!(schema.get_model("Tag").is_some());

        // Verify enums
        assert_eq!(schema.enums.len(), 1);
        assert!(schema.get_enum("Role").is_some());

        // Verify User model details
        let user = schema.get_model("User").unwrap();
        assert_eq!(user.table_name(), "users");
        assert_eq!(user.fields.len(), 8);
        assert!(user.has_attribute("index"));

        // Verify relations
        let post = schema.get_model("Post").unwrap();
        assert!(post.get_field("author").unwrap().is_relation());
    }

    // ==================== Error Handling ====================

    #[test]
    fn test_parse_invalid_syntax() {
        let result = parse_schema("model { broken }");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_empty_schema() {
        let schema = parse_schema("").unwrap();
        assert!(schema.models.is_empty());
        assert!(schema.enums.is_empty());
    }

    #[test]
    fn test_parse_whitespace_only() {
        let schema = parse_schema("   \n\t   \n   ").unwrap();
        assert!(schema.models.is_empty());
    }

    #[test]
    fn test_parse_comments_only() {
        let schema = parse_schema(
            r#"
            // This is a comment
            // Another comment
        "#,
        )
        .unwrap();
        assert!(schema.models.is_empty());
    }

    // ==================== Edge Cases ====================

    #[test]
    fn test_parse_model_with_no_fields() {
        // Models with no fields should still parse (might be invalid semantically but syntactically ok)
        let result = parse_schema(
            r#"
            model Empty {
            }
        "#,
        );
        // This might error or succeed depending on grammar - just verify it doesn't panic
        let _ = result;
    }

    #[test]
    fn test_parse_long_identifier() {
        let schema = parse_schema(
            r#"
            model VeryLongModelNameThatIsStillValid {
                someVeryLongFieldNameThatShouldWork Int @id
            }
        "#,
        )
        .unwrap();

        assert!(
            schema
                .get_model("VeryLongModelNameThatIsStillValid")
                .is_some()
        );
    }

    #[test]
    fn test_parse_underscore_identifiers() {
        let schema = parse_schema(
            r#"
            model user_account {
                user_id     Int @id
                created_at  DateTime
            }
        "#,
        )
        .unwrap();

        let model = schema.get_model("user_account").unwrap();
        assert!(model.get_field("user_id").is_some());
        assert!(model.get_field("created_at").is_some());
    }

    #[test]
    fn test_parse_negative_default() {
        let schema = parse_schema(
            r#"
            model Config {
                id       Int @id
                minValue Int @default(-100)
            }
        "#,
        )
        .unwrap();

        let config = schema.get_model("Config").unwrap();
        let min_value = config.get_field("minValue").unwrap();
        let attrs = min_value.extract_attributes();
        assert!(attrs.default.is_some());
    }

    #[test]
    fn test_parse_float_default() {
        let schema = parse_schema(
            r#"
            model Product {
                id    Int   @id
                price Float @default(9.99)
            }
        "#,
        )
        .unwrap();

        let product = schema.get_model("Product").unwrap();
        let price = product.get_field("price").unwrap();
        let attrs = price.extract_attributes();
        assert!(attrs.default.is_some());
    }

    // ==================== Server Group Parsing ====================

    #[test]
    fn test_parse_simple_server_group() {
        let schema = parse_schema(
            r#"
            serverGroup MainCluster {
                server primary {
                    url = "postgres://localhost/db"
                    role = "primary"
                }
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.server_groups.len(), 1);
        let cluster = schema.get_server_group("MainCluster").unwrap();
        assert_eq!(cluster.servers.len(), 1);
        assert!(cluster.servers.contains_key("primary"));
    }

    #[test]
    fn test_parse_server_group_with_multiple_servers() {
        let schema = parse_schema(
            r#"
            serverGroup ReadReplicas {
                server primary {
                    url = "postgres://primary.db.com/app"
                    role = "primary"
                    weight = 1
                }

                server replica1 {
                    url = "postgres://replica1.db.com/app"
                    role = "replica"
                    weight = 2
                }

                server replica2 {
                    url = "postgres://replica2.db.com/app"
                    role = "replica"
                    weight = 2
                }
            }
        "#,
        )
        .unwrap();

        let cluster = schema.get_server_group("ReadReplicas").unwrap();
        assert_eq!(cluster.servers.len(), 3);

        let primary = cluster.servers.get("primary").unwrap();
        assert_eq!(primary.role(), Some(ServerRole::Primary));
        assert_eq!(primary.weight(), Some(1));

        let replica1 = cluster.servers.get("replica1").unwrap();
        assert_eq!(replica1.role(), Some(ServerRole::Replica));
        assert_eq!(replica1.weight(), Some(2));
    }

    #[test]
    fn test_parse_server_group_with_attributes() {
        let schema = parse_schema(
            r#"
            serverGroup ProductionCluster {
                @@strategy(ReadReplica)
                @@loadBalance(RoundRobin)

                server main {
                    url = "postgres://main/db"
                    role = "primary"
                }
            }
        "#,
        )
        .unwrap();

        let cluster = schema.get_server_group("ProductionCluster").unwrap();
        assert!(cluster.attributes.iter().any(|a| a.name.name == "strategy"));
        assert!(
            cluster
                .attributes
                .iter()
                .any(|a| a.name.name == "loadBalance")
        );
    }

    #[test]
    fn test_parse_server_group_with_env_vars() {
        let schema = parse_schema(
            r#"
            serverGroup EnvCluster {
                server db1 {
                    url = env("PRIMARY_DB_URL")
                    role = "primary"
                }
            }
        "#,
        )
        .unwrap();

        let cluster = schema.get_server_group("EnvCluster").unwrap();
        let server = cluster.servers.get("db1").unwrap();

        // Check that the URL is stored as an env var reference
        if let Some(ServerPropertyValue::EnvVar(var)) = server.get_property("url") {
            assert_eq!(var, "PRIMARY_DB_URL");
        } else {
            panic!("Expected env var for url property");
        }
    }

    #[test]
    fn test_parse_server_group_with_boolean_property() {
        let schema = parse_schema(
            r#"
            serverGroup TestCluster {
                server replica {
                    url = "postgres://replica/db"
                    role = "replica"
                    readOnly = true
                }
            }
        "#,
        )
        .unwrap();

        let cluster = schema.get_server_group("TestCluster").unwrap();
        let server = cluster.servers.get("replica").unwrap();
        assert!(server.is_read_only());
    }

    #[test]
    fn test_parse_server_group_with_numeric_properties() {
        let schema = parse_schema(
            r#"
            serverGroup NumericCluster {
                server db {
                    url = "postgres://localhost/db"
                    weight = 5
                    priority = 1
                    maxConnections = 100
                }
            }
        "#,
        )
        .unwrap();

        let cluster = schema.get_server_group("NumericCluster").unwrap();
        let server = cluster.servers.get("db").unwrap();

        assert_eq!(server.weight(), Some(5));
        assert_eq!(server.priority(), Some(1));
        assert_eq!(server.max_connections(), Some(100));
    }

    #[test]
    fn test_parse_server_group_with_region() {
        let schema = parse_schema(
            r#"
            serverGroup GeoCluster {
                server usEast {
                    url = "postgres://us-east.db.com/app"
                    role = "replica"
                    region = "us-east-1"
                }

                server usWest {
                    url = "postgres://us-west.db.com/app"
                    role = "replica"
                    region = "us-west-2"
                }
            }
        "#,
        )
        .unwrap();

        let cluster = schema.get_server_group("GeoCluster").unwrap();

        let us_east = cluster.servers.get("usEast").unwrap();
        assert_eq!(us_east.region(), Some("us-east-1"));

        let us_west = cluster.servers.get("usWest").unwrap();
        assert_eq!(us_west.region(), Some("us-west-2"));

        // Test region filtering
        let us_east_servers = cluster.servers_in_region("us-east-1");
        assert_eq!(us_east_servers.len(), 1);
    }

    #[test]
    fn test_parse_multiple_server_groups() {
        let schema = parse_schema(
            r#"
            serverGroup Cluster1 {
                server db1 {
                    url = "postgres://db1/app"
                }
            }

            serverGroup Cluster2 {
                server db2 {
                    url = "postgres://db2/app"
                }
            }

            serverGroup Cluster3 {
                server db3 {
                    url = "postgres://db3/app"
                }
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.server_groups.len(), 3);
        assert!(schema.get_server_group("Cluster1").is_some());
        assert!(schema.get_server_group("Cluster2").is_some());
        assert!(schema.get_server_group("Cluster3").is_some());
    }

    #[test]
    fn test_parse_schema_with_models_and_server_groups() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int    @id @auto
                email String @unique
            }

            serverGroup Database {
                @@strategy(ReadReplica)

                server primary {
                    url = env("DATABASE_URL")
                    role = "primary"
                }
            }

            model Post {
                id       Int    @id @auto
                title    String
                authorId Int
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.models.len(), 2);
        assert!(schema.get_model("User").is_some());
        assert!(schema.get_model("Post").is_some());

        assert_eq!(schema.server_groups.len(), 1);
        assert!(schema.get_server_group("Database").is_some());
    }

    #[test]
    fn test_parse_server_group_with_health_check() {
        let schema = parse_schema(
            r#"
            serverGroup HealthyCluster {
                server monitored {
                    url = "postgres://localhost/db"
                    healthCheck = "/health"
                }
            }
        "#,
        )
        .unwrap();

        let cluster = schema.get_server_group("HealthyCluster").unwrap();
        let server = cluster.servers.get("monitored").unwrap();
        assert_eq!(server.health_check(), Some("/health"));
    }

    #[test]
    fn test_server_group_failover_order() {
        let schema = parse_schema(
            r#"
            serverGroup FailoverCluster {
                server db3 {
                    url = "postgres://db3/app"
                    priority = 3
                }

                server db1 {
                    url = "postgres://db1/app"
                    priority = 1
                }

                server db2 {
                    url = "postgres://db2/app"
                    priority = 2
                }
            }
        "#,
        )
        .unwrap();

        let cluster = schema.get_server_group("FailoverCluster").unwrap();
        let ordered = cluster.failover_order();

        assert_eq!(ordered[0].name.name.as_str(), "db1");
        assert_eq!(ordered[1].name.name.as_str(), "db2");
        assert_eq!(ordered[2].name.name.as_str(), "db3");
    }

    #[test]
    fn test_server_group_names() {
        let schema = parse_schema(
            r#"
            serverGroup Alpha {
                server s1 { url = "pg://a" }
            }
            serverGroup Beta {
                server s2 { url = "pg://b" }
            }
        "#,
        )
        .unwrap();

        let names: Vec<_> = schema.server_group_names().collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"Alpha"));
        assert!(names.contains(&"Beta"));
    }

    // ==================== Policy Parsing ====================

    #[test]
    fn test_parse_simple_policy() {
        let schema = parse_schema(
            r#"
            policy UserReadOwn on User {
                for SELECT
                using "id = current_user_id()"
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.policies.len(), 1);
        let policy = schema.get_policy("UserReadOwn").unwrap();
        assert_eq!(policy.name(), "UserReadOwn");
        assert_eq!(policy.table(), "User");
        assert!(policy.applies_to(PolicyCommand::Select));
        assert!(!policy.applies_to(PolicyCommand::Insert));
        assert_eq!(policy.using_expr.as_deref(), Some("id = current_user_id()"));
    }

    #[test]
    fn test_parse_policy_with_multiple_commands() {
        let schema = parse_schema(
            r#"
            policy UserModify on User {
                for [SELECT, UPDATE, DELETE]
                using "id = auth.uid()"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("UserModify").unwrap();
        assert!(policy.applies_to(PolicyCommand::Select));
        assert!(policy.applies_to(PolicyCommand::Update));
        assert!(policy.applies_to(PolicyCommand::Delete));
        assert!(!policy.applies_to(PolicyCommand::Insert));
    }

    #[test]
    fn test_parse_policy_with_all_command() {
        let schema = parse_schema(
            r#"
            policy UserAll on User {
                for ALL
                using "true"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("UserAll").unwrap();
        assert!(policy.applies_to(PolicyCommand::Select));
        assert!(policy.applies_to(PolicyCommand::Insert));
        assert!(policy.applies_to(PolicyCommand::Update));
        assert!(policy.applies_to(PolicyCommand::Delete));
    }

    #[test]
    fn test_parse_policy_with_roles() {
        let schema = parse_schema(
            r#"
            policy AuthenticatedRead on Document {
                for SELECT
                to authenticated
                using "true"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("AuthenticatedRead").unwrap();
        let roles = policy.effective_roles();
        assert!(roles.contains(&"authenticated"));
    }

    #[test]
    fn test_parse_policy_with_multiple_roles() {
        let schema = parse_schema(
            r#"
            policy AdminModerator on Post {
                for [UPDATE, DELETE]
                to [admin, moderator]
                using "true"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("AdminModerator").unwrap();
        let roles = policy.effective_roles();
        assert!(roles.contains(&"admin"));
        assert!(roles.contains(&"moderator"));
    }

    #[test]
    fn test_parse_policy_restrictive() {
        let schema = parse_schema(
            r#"
            policy OrgRestriction on Document {
                as RESTRICTIVE
                for SELECT
                using "org_id = current_org_id()"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("OrgRestriction").unwrap();
        assert!(policy.is_restrictive());
        assert!(!policy.is_permissive());
    }

    #[test]
    fn test_parse_policy_permissive_explicit() {
        let schema = parse_schema(
            r#"
            policy Permissive on User {
                as PERMISSIVE
                for SELECT
                using "true"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("Permissive").unwrap();
        assert!(policy.is_permissive());
    }

    #[test]
    fn test_parse_policy_with_check() {
        let schema = parse_schema(
            r#"
            policy InsertOwn on Post {
                for INSERT
                to authenticated
                check "author_id = current_user_id()"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("InsertOwn").unwrap();
        assert!(policy.applies_to(PolicyCommand::Insert));
        assert_eq!(
            policy.check_expr.as_deref(),
            Some("author_id = current_user_id()")
        );
        assert!(policy.using_expr.is_none());
    }

    #[test]
    fn test_parse_policy_with_both_expressions() {
        let schema = parse_schema(
            r#"
            policy UpdateOwn on Post {
                for UPDATE
                using "author_id = current_user_id()"
                check "author_id = current_user_id()"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("UpdateOwn").unwrap();
        assert!(policy.using_expr.is_some());
        assert!(policy.check_expr.is_some());
    }

    #[test]
    fn test_parse_policy_multiline_expression() {
        let schema = parse_schema(
            r#"
            policy ComplexCheck on Document {
                for SELECT
                using """
                    (is_public = true)
                    OR (owner_id = current_user_id())
                    OR (id IN (SELECT document_id FROM shares WHERE user_id = current_user_id()))
                """
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("ComplexCheck").unwrap();
        assert!(policy.using_expr.is_some());
        let expr = policy.using_expr.as_ref().unwrap();
        assert!(expr.contains("is_public = true"));
        assert!(expr.contains("owner_id = current_user_id()"));
        assert!(expr.contains("SELECT document_id FROM shares"));
    }

    #[test]
    fn test_parse_multiple_policies() {
        let schema = parse_schema(
            r#"
            policy UserRead on User {
                for SELECT
                using "true"
            }

            policy UserInsert on User {
                for INSERT
                check "id = current_user_id()"
            }

            policy PostRead on Post {
                for SELECT
                using "published = true OR author_id = current_user_id()"
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.policies.len(), 3);
        assert!(schema.get_policy("UserRead").is_some());
        assert!(schema.get_policy("UserInsert").is_some());
        assert!(schema.get_policy("PostRead").is_some());
    }

    #[test]
    fn test_parse_policy_with_model() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int    @id @auto
                email String @unique
            }

            policy UserReadOwn on User {
                for SELECT
                to authenticated
                using "id = auth.uid()"
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.models.len(), 1);
        assert_eq!(schema.policies.len(), 1);

        let policies = schema.policies_for("User");
        assert_eq!(policies.len(), 1);
        assert_eq!(policies[0].name(), "UserReadOwn");
    }

    #[test]
    fn test_parse_policies_for_multiple_models() {
        let schema = parse_schema(
            r#"
            policy UserPolicy1 on User {
                for SELECT
                using "true"
            }

            policy UserPolicy2 on User {
                for INSERT
                check "true"
            }

            policy PostPolicy on Post {
                for SELECT
                using "true"
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.policies_for("User").len(), 2);
        assert_eq!(schema.policies_for("Post").len(), 1);
        assert!(schema.has_policies("User"));
        assert!(schema.has_policies("Post"));
        assert!(!schema.has_policies("Comment"));
    }

    #[test]
    fn test_parse_policy_default_all_command() {
        let schema = parse_schema(
            r#"
            policy DefaultAll on User {
                using "id = current_user_id()"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("DefaultAll").unwrap();
        // When no 'for' clause, should default to ALL
        assert!(policy.applies_to(PolicyCommand::All));
    }

    #[test]
    fn test_parse_policy_case_insensitive_keywords() {
        let schema = parse_schema(
            r#"
            policy CaseTest on User {
                for select
                as permissive
                using "true"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("CaseTest").unwrap();
        assert!(policy.applies_to(PolicyCommand::Select));
        assert!(policy.is_permissive());
    }

    #[test]
    fn test_parse_policy_sql_generation() {
        let schema = parse_schema(
            r#"
            model User {
                id Int @id

                @@map("users")
            }

            policy ReadOwn on User {
                for SELECT
                to authenticated
                using "id = auth.uid()"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("ReadOwn").unwrap();
        let sql = policy.to_sql("users");

        assert!(sql.contains("CREATE POLICY ReadOwn ON users"));
        assert!(sql.contains("FOR SELECT"));
        assert!(sql.contains("TO authenticated"));
        assert!(sql.contains("USING (id = auth.uid())"));
    }

    #[test]
    fn test_parse_policy_restrictive_sql() {
        let schema = parse_schema(
            r#"
            policy OrgBoundary on Document {
                as RESTRICTIVE
                for ALL
                using "org_id = current_org_id()"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("OrgBoundary").unwrap();
        let sql = policy.to_sql("documents");

        assert!(sql.contains("AS RESTRICTIVE"));
    }

    #[test]
    fn test_parse_policy_with_documentation() {
        let schema = parse_schema(
            r#"
            /// Users can only read their own data
            policy UserIsolation on User {
                for SELECT
                using "id = current_user_id()"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("UserIsolation").unwrap();
        if let Some(doc) = &policy.documentation {
            assert!(doc.text.contains("their own data"));
        }
    }

    #[test]
    fn test_parse_complex_rls_schema() {
        let schema = parse_schema(
            r#"
            model Organization {
                id   Int    @id @auto
                name String
            }

            model User {
                id    Int    @id @auto
                orgId Int
                email String @unique
            }

            model Document {
                id       Int     @id @auto
                title    String
                ownerId  Int
                orgId    Int
                isPublic Boolean @default(false)
            }

            /// Organization-level isolation
            policy OrgIsolation on Document {
                as RESTRICTIVE
                for ALL
                using "org_id = current_setting('app.current_org')::int"
            }

            /// Users can read public documents
            policy PublicRead on Document {
                for SELECT
                using "is_public = true"
            }

            /// Users can read their own documents
            policy OwnerRead on Document {
                for SELECT
                to authenticated
                using "owner_id = auth.uid()"
            }

            /// Users can only modify their own documents
            policy OwnerModify on Document {
                for [UPDATE, DELETE]
                to authenticated
                using "owner_id = auth.uid()"
                check "owner_id = auth.uid()"
            }

            /// Users can create documents in their org
            policy OrgInsert on Document {
                for INSERT
                to authenticated
                check "org_id = current_setting('app.current_org')::int"
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.models.len(), 3);
        assert_eq!(schema.policies.len(), 5);

        // Verify org isolation is restrictive
        let org_iso = schema.get_policy("OrgIsolation").unwrap();
        assert!(org_iso.is_restrictive());

        // Verify all Document policies
        let doc_policies = schema.policies_for("Document");
        assert_eq!(doc_policies.len(), 5);
    }

    // ==================== MSSQL Policy Parsing ====================

    #[test]
    fn test_parse_policy_with_mssql_schema() {
        let schema = parse_schema(
            r#"
            policy UserFilter on User {
                for SELECT
                using "UserId = @UserId"
                mssqlSchema "RLS"
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("UserFilter").unwrap();
        assert_eq!(policy.mssql_schema(), "RLS");
    }

    #[test]
    fn test_parse_policy_with_mssql_block_single() {
        let schema = parse_schema(
            r#"
            policy UserInsert on User {
                for INSERT
                check "UserId = @UserId"
                mssqlBlock AFTER_INSERT
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("UserInsert").unwrap();
        assert_eq!(policy.mssql_block_operations.len(), 1);
        assert_eq!(
            policy.mssql_block_operations[0],
            MssqlBlockOperation::AfterInsert
        );
    }

    #[test]
    fn test_parse_policy_with_mssql_block_list() {
        let schema = parse_schema(
            r#"
            policy UserModify on User {
                for [INSERT, UPDATE, DELETE]
                check "UserId = @UserId"
                mssqlBlock [AFTER_INSERT, AFTER_UPDATE, BEFORE_DELETE]
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("UserModify").unwrap();
        assert_eq!(policy.mssql_block_operations.len(), 3);
        assert!(
            policy
                .mssql_block_operations
                .contains(&MssqlBlockOperation::AfterInsert)
        );
        assert!(
            policy
                .mssql_block_operations
                .contains(&MssqlBlockOperation::AfterUpdate)
        );
        assert!(
            policy
                .mssql_block_operations
                .contains(&MssqlBlockOperation::BeforeDelete)
        );
    }

    #[test]
    fn test_parse_policy_full_mssql_config() {
        let schema = parse_schema(
            r#"
            policy TenantIsolation on Order {
                for ALL
                using "TenantId = @TenantId"
                check "TenantId = @TenantId"
                mssqlSchema "MultiTenant"
                mssqlBlock [AFTER_INSERT, BEFORE_UPDATE, AFTER_UPDATE, BEFORE_DELETE]
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("TenantIsolation").unwrap();

        // Verify standard options
        assert!(policy.applies_to(PolicyCommand::All));
        assert!(policy.using_expr.is_some());
        assert!(policy.check_expr.is_some());

        // Verify MSSQL options
        assert_eq!(policy.mssql_schema(), "MultiTenant");
        assert_eq!(policy.mssql_block_operations.len(), 4);

        // Test SQL generation
        let mssql = policy.to_mssql_sql("dbo.Orders", "TenantId");
        assert!(mssql.schema_sql.contains("MultiTenant"));
        assert!(mssql.function_sql.contains("fn_TenantIsolation_predicate"));
    }

    #[test]
    fn test_parse_policy_mssql_block_case_variants() {
        // Test different case variants for block operations
        let schema = parse_schema(
            r#"
            policy Test1 on User {
                for INSERT
                check "true"
                mssqlBlock after_insert
            }
        "#,
        )
        .unwrap();

        let policy = schema.get_policy("Test1").unwrap();
        assert_eq!(policy.mssql_block_operations.len(), 1);
        assert_eq!(
            policy.mssql_block_operations[0],
            MssqlBlockOperation::AfterInsert
        );
    }

    #[test]
    fn test_parse_mixed_postgres_mssql_schema() {
        let schema = parse_schema(
            r#"
            model User {
                id    Int    @id @auto
                email String @unique
            }

            // PostgreSQL-style policy (works on both, MSSQL uses defaults)
            policy UserReadOwn on User {
                for SELECT
                to authenticated
                using "id = current_user_id()"
            }

            // MSSQL-optimized policy with explicit settings
            policy UserModifyOwn on User {
                for [INSERT, UPDATE, DELETE]
                to authenticated
                using "id = current_user_id()"
                check "id = current_user_id()"
                mssqlSchema "Security"
                mssqlBlock [AFTER_INSERT, BEFORE_UPDATE, AFTER_UPDATE, BEFORE_DELETE]
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.policies.len(), 2);

        // First policy uses defaults for MSSQL
        let read_policy = schema.get_policy("UserReadOwn").unwrap();
        assert_eq!(read_policy.mssql_schema(), "Security"); // default
        assert!(read_policy.mssql_block_operations.is_empty()); // will use auto-generated

        // Second policy has explicit MSSQL config
        let modify_policy = schema.get_policy("UserModifyOwn").unwrap();
        assert_eq!(modify_policy.mssql_schema(), "Security");
        assert_eq!(modify_policy.mssql_block_operations.len(), 4);

        // Both should generate valid PostgreSQL SQL
        let pg_sql = read_policy.to_postgres_sql("users");
        assert!(pg_sql.contains("CREATE POLICY UserReadOwn ON users"));

        // Both should generate valid MSSQL SQL
        let mssql = modify_policy.to_mssql_sql("dbo.Users", "id");
        assert!(mssql.policy_sql.contains("Security.UserModifyOwn"));
    }

    // ==================== Datasource Parsing ====================

    #[test]
    fn test_parse_datasource_url_env() {
        let schema = parse_schema(
            r#"
            datasource db {
                provider = "postgresql"
                url = env("DATABASE_URL")
            }
        "#,
        )
        .unwrap();

        let ds = schema.datasource.expect("datasource parsed");
        assert_eq!(ds.provider, crate::ast::DatabaseProvider::PostgreSQL);
        assert_eq!(ds.url_env.as_deref(), Some("DATABASE_URL"));
        assert!(ds.url.is_none());
    }

    /// SQL Server and DuckDB are providers, under the names `prax.toml`
    /// takes; `mongo` and `pg` are aliases there too.
    #[test]
    fn every_provider_name_is_read() {
        for (name, provider) in [
            ("postgresql", "postgresql"),
            ("Postgres", "postgresql"),
            ("pg", "postgresql"),
            ("mysql", "mysql"),
            ("mariadb", "mariadb"),
            ("sqlite", "sqlite"),
            ("sqlite3", "sqlite"),
            ("mssql", "mssql"),
            ("sqlserver", "mssql"),
            ("sql_server", "mssql"),
            ("duckdb", "duckdb"),
            ("mongodb", "mongodb"),
            ("mongo", "mongodb"),
        ] {
            let schema = parse_schema(&format!("datasource db {{\n  provider = \"{name}\"\n}}\n"))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            let read = schema.datasource.map(|d| d.provider.as_str());
            assert_eq!(read, Some(provider), "{name}");
        }
    }

    /// Any other provider is an error, not PostgreSQL, and names those there
    /// are. Without `provider`, the datasource is PostgreSQL's.
    #[test]
    fn an_unknown_provider_is_an_error() {
        for value in ["\"oracle\"", "\"\"", "env(\"PROVIDER\")"] {
            let error = parse_schema(&format!("datasource main {{\n  provider = {value}\n}}\n"))
                .expect_err(value)
                .to_string();
            for needle in [
                "main",
                value.trim_matches('"'),
                "\"postgresql\" (or \"postgres\", \"pg\")",
                "\"mssql\" (or \"sqlserver\", \"sql_server\")",
                "\"duckdb\"",
            ] {
                assert!(error.contains(needle), "{needle}: {error}");
            }
        }
        let schema = parse_schema("datasource db {\n  url = \"x://y\"\n}\n").unwrap();
        let provider = schema.datasource.map(|d| d.provider.as_str());
        assert_eq!(provider, Some("postgresql"));
    }

    #[test]
    fn test_parse_datasource_url_literal() {
        let schema = parse_schema(
            r#"
            datasource db {
                provider = "mysql"
                url = "mysql://localhost/mydb"
            }
        "#,
        )
        .unwrap();

        let ds = schema.datasource.expect("datasource parsed");
        assert_eq!(ds.url.as_deref(), Some("mysql://localhost/mydb"));
        assert!(ds.url_env.is_none());
    }

    #[test]
    fn test_parse_datasource_extensions() {
        let schema = parse_schema(
            r#"
            datasource db {
                provider = "postgresql"
                url = env("DATABASE_URL")
                extensions = [vector(version: "1.2.0"), pg_trgm]
            }
        "#,
        )
        .unwrap();

        let ds = schema.datasource.expect("datasource parsed");
        assert_eq!(ds.extensions.len(), 2);
        assert!(ds.has_extension("vector"));
        assert!(ds.has_extension("pg_trgm"));
        let vector = ds
            .extensions
            .iter()
            .find(|e| e.name() == "vector")
            .expect("vector extension parsed");
        assert_eq!(vector.version.as_deref(), Some("1.2.0"));
    }

    #[test]
    fn test_parse_datasource_url_ident_rejected() {
        let err = parse_schema(
            r#"
            datasource db {
                provider = "postgresql"
                url = not_a_url
            }
        "#,
        )
        .expect_err("bare-identifier url must be rejected, not silently dropped");
        assert!(
            err.to_string().contains("url"),
            "error should mention `url`: {err}"
        );
    }

    #[test]
    fn test_parse_datasource_extensions_rejected() {
        let err = parse_schema(
            r#"
            datasource db {
                provider = "postgresql"
                url = env("DATABASE_URL")
                extensions = "vector"
            }
        "#,
        )
        .expect_err("non-array extensions must be rejected, not silently dropped");
        assert!(
            err.to_string().contains("extensions"),
            "error should mention `extensions`: {err}"
        );
    }

    /// A syntax error names its line and column; an extension name with a
    /// `-` (`uuid-ossp`) is one, and the message says to write `uuid_ossp`.
    /// The documented form parses.
    #[test]
    fn a_syntax_error_names_its_line_and_column() {
        let err = parse_schema(
            "datasource db {\n    provider   = \"postgresql\"\n    \
             extensions = [pg_trgm, vector, uuid-ossp]\n}\n",
        )
        .expect_err("`uuid-ossp` is no identifier");
        let message = err.to_string();
        assert!(message.contains("line 3, column"), "{message}");
        assert!(message.contains("uuid_ossp"), "{message}");

        let err = parse_schema("model User {\n  id Int @id\n  name String @@\n}\n")
            .expect_err("a syntax error");
        assert!(err.to_string().contains("line 3, column"), "{err}");

        let schema = parse_schema(
            "datasource db {\n    provider   = \"postgresql\"\n    \
             extensions = [pg_trgm, vector, uuid_ossp]\n}\n",
        )
        .unwrap();
        let names: Vec<&str> = schema
            .datasource
            .as_ref()
            .unwrap()
            .extensions
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, ["pg_trgm", "vector", "uuid_ossp"]);

        // The docs' list (docs/src/pages/database/postgresql.astro).
        let schema = parse_schema(
            "datasource db {\n    provider   = \"postgresql\"\n    extensions = [\n        \
             pg_trgm,      // Trigram similarity for fuzzy text search\n        \
             vector,       // pgvector for AI/ML embeddings\n        \
             uuid_ossp,    // uuid-ossp: UUID generation functions (write - as _)\n        \
             pgcrypto,     // Cryptographic functions\n        \
             fuzzystrmatch // Fuzzy string matching\n    ]\n}\n",
        )
        .unwrap();
        assert_eq!(schema.datasource.as_ref().unwrap().extensions.len(), 5);
    }

    #[test]
    fn test_parse_datasource_extension_version_empty_rejected() {
        let err = parse_schema(
            r#"
            datasource db {
                provider = "postgresql"
                url = env("DATABASE_URL")
                extensions = [vector(version: "")]
            }
        "#,
        )
        .expect_err("empty extension version must be rejected");
        assert!(
            err.to_string().contains("version"),
            "error should mention `version`: {err}"
        );
    }

    #[test]
    fn test_parse_datasource_extension_version_plus_rejected() {
        // Policy pin: the version charset is deliberately strict
        // ([A-Za-z0-9._-]+). `+` is harmless inside single quotes but
        // no real-world Postgres extension version uses it, so it stays
        // rejected rather than widening the injection-relevant charset.
        let err = parse_schema(
            r#"
            datasource db {
                provider = "postgresql"
                url = env("DATABASE_URL")
                extensions = [vector(version: "1.0+beta")]
            }
        "#,
        )
        .expect_err("extension version containing `+` must be rejected");
        assert!(
            err.to_string().contains("version"),
            "error should mention `version`: {err}"
        );
    }

    // ==================== Field Blocks And Clauses ====================

    /// An attribute's name and arguments without their spans.
    type Shape = (String, Vec<(Option<String>, AttributeValue)>);

    fn shapes(attrs: &[Attribute]) -> Vec<Shape> {
        attrs
            .iter()
            .map(|a| {
                (
                    a.name().to_string(),
                    a.args
                        .iter()
                        .map(|arg| {
                            (
                                arg.name.as_ref().map(|n| n.as_str().to_string()),
                                arg.value.clone(),
                            )
                        })
                        .collect(),
                )
            })
            .collect()
    }

    fn field_shapes(schema: &str, field: &str) -> Vec<Shape> {
        let schema = parse_schema(schema).unwrap_or_else(|e| panic!("{e}\n{schema}"));
        let model = schema.get_model("M").expect("model M");
        shapes(&model.get_field(field).expect("field").attributes)
    }

    fn syntax_message(schema: &str) -> String {
        match parse_schema(schema).expect_err("must not parse") {
            SchemaError::SyntaxError { message, .. } => message,
            other => panic!("expected a syntax error, got {other:?}"),
        }
    }

    #[test]
    fn test_clause_forms_equal_their_inline_attributes() {
        let cases = [
            ("@unique", "unique"),
            (r#"@map("email_address")"#, r#"map "email_address""#),
            (r#"@map("email_address")"#, r#"map("email_address")"#),
            ("@default(now())", "default now()"),
            ("@default(-1.5)", "default -1.5"),
            ("@default(true)", "default true"),
            ("@db.VarChar(255)", "db.VarChar(255)"),
            ("@validate.email", "validate.email"),
            ("@count(posts.views)", "count posts.views"),
            (
                r#"@relation("Manager", fields: [mgrId], references: [id])"#,
                r#"relation "Manager", fields: [mgrId], references: [id]"#,
            ),
            (
                r#"@relation("Manager", fields: [mgrId], references: [id])"#,
                "relation \"Manager\" {\n fields: [mgrId]\n references: [id]\n }",
            ),
            (
                "@relation(fields: [a], references: [id], onDelete: Cascade)",
                "relation fields: [a] {\n references: [id],\n onDelete: Cascade,\n }",
            ),
            (
                "@relation(fields: [a], references: [id])",
                "relation { fields: [a], references: [id] }",
            ),
        ];
        for (inline, clause) in cases {
            let inline_schema = format!("model M {{\n f Int {inline}\n}}");
            let block_schema = format!("model M {{\n f Int {{\n {clause}\n }}\n}}");
            assert_eq!(
                field_shapes(&inline_schema, "f"),
                field_shapes(&block_schema, "f"),
                "`{inline}` and `{clause}`"
            );
        }
    }

    #[test]
    fn test_field_block_keeps_clause_order() {
        let attrs = field_shapes(
            r#"
            model M {
                id Int @id
                slug String {
                    unique              // a comment
                    map "url_slug"
                    /// not kept, but allowed

                    db.VarChar(255)
                    validate.slug
                }
                title String
            }
        "#,
            "slug",
        );
        let names: Vec<_> = attrs.iter().map(|a| a.0.as_str()).collect();
        assert_eq!(names, ["unique", "map", "db.VarChar", "validate.slug"]);
    }

    #[test]
    fn test_field_block_on_one_line_and_empty() {
        let schema = "model M {\n a Int { unique }\n b Int { }\n c Int {}\n d Int\n}";
        assert_eq!(
            field_shapes(schema, "a"),
            vec![("unique".to_string(), vec![])]
        );
        assert!(field_shapes(schema, "b").is_empty());
        assert!(field_shapes(schema, "c").is_empty());
        assert!(field_shapes(schema, "d").is_empty());
    }

    #[test]
    fn test_one_line_is_one_clause() {
        // Two names on a line are an attribute and its argument, not two
        // attributes: a clause ends at the end of its line.
        let attrs = field_shapes("model M {\n a Int {\n generated \"x\"\n stored\n }\n}", "a");
        assert_eq!(attrs.len(), 2);
        // On the closing brace's line that reading would hide a mistake
        // (`{ id auto }` as `id(auto)`), so it is refused.
        for src in [
            "model M {\n a Int { id auto }\n}",
            "model M {\n a Int { map \"x\" }\n}",
            "model M {\n a Int {\n unique\n default stored }\n}",
            "enum E {\n A { map \"a\" }\n}",
        ] {
            let message = syntax_message(src);
            assert!(message.contains("must end their line"), "{src}: {message}");
        }
        let attrs = field_shapes("model M {\n a Int { default(stored) }\n}", "a");
        assert_eq!(attrs.len(), 1);
        let attrs = field_shapes(
            "model M {\n a Int { relation \"R\" { fields: [b] } }\n}",
            "a",
        );
        assert_eq!(attrs[0].1.len(), 2);
        // A model-level attribute has no such neighbour to swallow.
        let schema = parse_schema("model M { id Int @id @@map \"m\" }").unwrap();
        assert_eq!(schema.get_model("M").unwrap().attributes[0].args.len(), 1);
    }

    #[test]
    fn test_field_block_span_covers_the_named_block() {
        let src = "model M {\n a Int {\n relation {\n fields: [b]\n }\n }\n}";
        let schema = parse_schema(src).unwrap();
        let attr = &schema
            .get_model("M")
            .unwrap()
            .get_field("a")
            .unwrap()
            .attributes[0];
        let text = &src[attr.span.start..attr.span.end];
        assert!(
            text.starts_with("relation {") && text.ends_with('}'),
            "{text}"
        );
    }

    #[test]
    fn test_field_blocks_in_views_and_types() {
        let schema = parse_schema(
            r#"
            view V {
                total Int {
                    map "total_amount"
                }
            }

            type Address {
                street String {
                    map "street_line"
                    db.VarChar(120)
                }
            }
        "#,
        )
        .unwrap();
        let view = schema.get_view("V").unwrap();
        assert_eq!(view.fields["total"].attributes[0].name(), "map");
        let ty = schema.get_type("Address").unwrap();
        assert_eq!(ty.fields["street"].attributes.len(), 2);
    }

    #[test]
    fn test_enum_variant_block() {
        let schema = parse_schema(
            r#"
            enum Status {
                Active
                Suspended {
                    map "suspended_by_admin"
                }
                Closed @map("closed")

                @@map("account_status")
            }
        "#,
        )
        .unwrap();
        let e = schema.get_enum("Status").unwrap();
        assert_eq!(e.variants.len(), 3);
        assert!(e.variants[0].attributes.is_empty());
        assert_eq!(
            e.variants[1].attributes[0].first_string_arg(),
            Some("suspended_by_admin")
        );
        assert_eq!(
            e.variants[2].attributes[0].first_string_arg(),
            Some("closed")
        );
        assert_eq!(e.attributes[0].first_string_arg(), Some("account_status"));
    }

    #[test]
    fn test_model_attribute_clause_forms_are_equal() {
        let forms = [
            r#"@@index([a, b], type: Hnsw, m: 32, name: "idx")"#,
            r#"@@index [a, b], type: Hnsw, m: 32, name: "idx""#,
            "@@index [a, b] {\n type: Hnsw\n m: 32\n name: \"idx\"\n }",
            "@@index([a, b]) {\n type: Hnsw,\n m: 32,\n name: \"idx\",\n }",
            "@@index(\n [\n a,\n b,\n ],\n type: Hnsw,\n m: 32,\n name: \"idx\",\n )",
        ];
        let parsed: Vec<_> = forms
            .iter()
            .map(|form| {
                let src = format!("model M {{\n a Int\n b Int\n\n {form}\n}}");
                let schema = parse_schema(&src).unwrap_or_else(|e| panic!("{e}\n{src}"));
                shapes(&schema.get_model("M").unwrap().attributes)
            })
            .collect();
        assert_eq!(parsed[0].len(), 1);
        assert_eq!(parsed[0][0].1.len(), 4);
        for (form, shape) in forms.iter().zip(&parsed) {
            assert_eq!(shape, &parsed[0], "{form}");
        }
    }

    #[test]
    fn test_model_attribute_span_includes_the_sigil() {
        let src = "model M {\n a Int\n @@index [a] {\n type: Hash\n }\n}";
        let schema = parse_schema(src).unwrap();
        let attr = &schema.get_model("M").unwrap().attributes[0];
        let text = &src[attr.span.start..attr.span.end];
        assert!(text.starts_with("@@index") && text.ends_with('}'), "{text}");
    }

    #[test]
    fn test_model_attribute_clause_in_view_enum_and_server_group() {
        let schema = parse_schema(
            r#"
            view V {
                a Int

                @@map "v_table"
            }

            enum E {
                A

                @@map "e_type"
            }

            serverGroup G {
                @@strategy(ReadReplica)

                server primary {
                    url = "postgres://localhost/db"
                }
            }
        "#,
        )
        .unwrap();
        assert_eq!(
            schema.get_view("V").unwrap().attributes[0].first_string_arg(),
            Some("v_table")
        );
        assert_eq!(
            schema.get_enum("E").unwrap().attributes[0].first_string_arg(),
            Some("e_type")
        );
        let group = schema.get_server_group("G").unwrap();
        assert_eq!(group.attributes[0].first_ident_arg(), Some("ReadReplica"));
    }

    #[test]
    fn test_lists_and_arguments_wrap() {
        let wrapped = r#"
            model M {
                a Int @default(
                    dbgenerated(
                        "nextval('s')",
                    ),
                )
                b Int[] @default([
                    1,
                    2,   // two
                    3
                ])

                @@unique([
                    a,
                    b,
                ])
            }
        "#;
        let flat = r#"
            model M {
                a Int @default(dbgenerated("nextval('s')"))
                b Int[] @default([1, 2, 3])

                @@unique([a, b])
            }
        "#;
        for field in ["a", "b"] {
            assert_eq!(field_shapes(wrapped, field), field_shapes(flat, field));
        }
        let model_attrs = |src: &str| {
            shapes(
                &parse_schema(src)
                    .unwrap()
                    .get_model("M")
                    .unwrap()
                    .attributes,
            )
        };
        assert_eq!(model_attrs(wrapped), model_attrs(flat));
    }

    #[test]
    fn test_triple_quoted_value_is_kept_byte_for_byte() {
        let text =
            "\n    (unit_price * quantity)\n      - coalesce(discount, 0) -- \"net\" \\ \n  ";
        let src =
            format!("model M {{\n total Int {{\n generated \"\"\"{text}\"\"\"\n stored\n }}\n}}");
        let attrs = field_shapes(&src, "total");
        assert_eq!(
            attrs[0].1,
            vec![(None, AttributeValue::String(text.to_string()))]
        );
        assert_eq!(attrs[1].0, "stored");

        // Inline too, and an empty one.
        let attrs = field_shapes(
            "model M {\n a Int @generated(\"\"\"a\nb\"\"\") @map(\"\"\"\"\"\")\n}",
            "a",
        );
        assert_eq!(
            attrs[0].1,
            vec![(None, AttributeValue::String("a\nb".to_string()))]
        );
        assert_eq!(
            attrs[1].1,
            vec![(None, AttributeValue::String(String::new()))]
        );
    }

    #[test]
    fn test_at_sign_inside_block_says_to_drop_it() {
        let message = syntax_message("model M {\n a Int {\n unique\n @map(\"x\")\n }\n}");
        assert!(message.starts_with("line 4, column 2:"), "{message}");
        assert!(message.contains("drop the `@`"), "{message}");
    }

    #[test]
    fn test_inline_attributes_with_block_is_rejected() {
        let message = syntax_message("model M {\n a Int @unique {\n map \"x\"\n }\n}");
        assert!(message.starts_with("line 2, column 16:"), "{message}");
        assert!(message.contains("not both"), "{message}");

        let message = syntax_message("enum E {\n A @map(\"a\") { map \"b\" }\n}");
        assert!(message.contains("not both"), "{message}");
    }

    #[test]
    fn test_named_argument_given_twice_is_rejected() {
        let message =
            syntax_message("model M {\n a Int {\n relation fields: [b] {\n fields: [c]\n }\n }\n}");
        assert!(message.starts_with("line 4, column 2:"), "{message}");
        assert!(
            message.contains("argument `fields` is given twice"),
            "{message}"
        );

        let message = syntax_message("model M {\n a Int\n @@index [a] {\n m: 1\n m: 2\n }\n}");
        assert!(message.contains("argument `m` is given twice"), "{message}");
    }

    #[test]
    fn test_positional_value_in_named_block_is_rejected() {
        let message = syntax_message("model M {\n a Int {\n relation {\n \"Manager\"\n }\n }\n}");
        assert!(message.starts_with("line 4, column 2:"), "{message}");
        assert!(message.contains("only `key: value` entries"), "{message}");
    }

    #[test]
    fn test_three_at_signs_on_model_attribute_is_rejected() {
        let message = syntax_message("model M {\n a Int\n @@@index([a])\n}");
        assert!(message.contains("drop one `@`"), "{message}");
    }

    #[test]
    fn test_bare_clause_in_model_body_is_not_an_attribute() {
        // Without `@@` a line in a model body is a field, which is why
        // model-level attributes keep their sigil.
        let schema = parse_schema("model M {\n search english\n}").unwrap();
        let model = schema.get_model("M").unwrap();
        assert!(model.attributes.is_empty());
        assert!(model.get_field("search").is_some());
    }

    mod block_properties {
        use super::*;
        use proptest::prelude::*;

        fn value() -> impl Strategy<Value = String> {
            prop_oneof![
                "[a-z][a-zA-Z0-9_]{0,8}".prop_map(|s| s),
                (-1000i64..1000).prop_map(|n| n.to_string()),
                "[ a-zA-Z0-9_=<>()']{0,12}".prop_map(|s| format!("\"{s}\"")),
                prop::collection::vec("[a-z][a-zA-Z0-9]{0,5}", 1..4)
                    .prop_map(|items| format!("[{}]", items.join(", "))),
                "[a-z][a-zA-Z]{0,5}".prop_map(|s| format!("{s}()")),
            ]
        }

        /// Positional values and `key: value` pairs, already rendered.
        fn attribute() -> impl Strategy<Value = (String, Vec<String>, Vec<String>)> {
            (
                "[a-z][a-zA-Z]{0,8}(\\.[A-Z][a-zA-Z]{0,6})?",
                prop::collection::vec(value(), 0..3),
                prop::collection::btree_map("[a-z][a-zA-Z]{0,6}", value(), 0..4),
            )
                .prop_map(|(name, positional, named)| {
                    let named = named
                        .into_iter()
                        .map(|(k, v)| format!("{k}: {v}"))
                        .collect();
                    (name, positional, named)
                })
        }

        proptest! {
            /// Any attributes written inline read the same written as a
            /// block, with the named arguments in a block of their own.
            #[test]
            fn inline_and_block_forms_parse_equal(
                attrs in prop::collection::vec(attribute(), 0..5)
            ) {
                let mut inline = String::from("model M {\n f Int");
                let mut block = String::from("model M {\n f Int {\n");
                for (name, positional, named) in &attrs {
                    let all: Vec<_> = positional.iter().chain(named).cloned().collect();
                    if all.is_empty() {
                        inline.push_str(&format!(" @{name}"));
                    } else {
                        inline.push_str(&format!(" @{name}({})", all.join(", ")));
                    }
                    block.push_str(&format!("  {name}"));
                    // A bare name as an argument takes parentheses.
                    let name_like = |v: &String| {
                        v.starts_with(|c: char| c.is_ascii_alphabetic())
                            && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    };
                    if positional.iter().any(name_like) {
                        block.push_str(&format!("({})", positional.join(", ")));
                    } else if !positional.is_empty() {
                        block.push_str(&format!(" {}", positional.join(", ")));
                    }
                    if !named.is_empty() {
                        block.push_str(&format!(" {{\n   {}\n  }}", named.join("\n   ")));
                    }
                    block.push('\n');
                }
                inline.push_str("\n}");
                block.push_str(" }\n}");
                prop_assert_eq!(field_shapes(&inline, "f"), field_shapes(&block, "f"));
            }
        }
    }

    fn index_schema(attr: &str) -> String {
        format!("model Doc {{\n  id     Int @id\n  userId Int\n  at     DateTime\n\n  {attr}\n}}\n")
    }

    /// `[userId, at(sort: Desc)]`: a column's order, on `@@index` and
    /// `@@unique`, with the index's own options after it.
    #[test]
    fn index_columns_have_an_order() {
        use crate::ast::{IndexField, NullsOrder, SortOrder};
        let field = |name: &str, sort, nulls| IndexField {
            name: name.into(),
            sort,
            nulls,
        };
        let plain = |name: &str| field(name, SortOrder::Asc, None);
        for (columns, expected, written) in [
            (
                "[userId, at(sort: Desc)]",
                vec![plain("userId"), field("at", SortOrder::Desc, None)],
                "[userId, at(sort: Desc)]",
            ),
            (
                "[ at ( sort : desc , nulls : LAST ) , userId ]",
                vec![
                    field("at", SortOrder::Desc, Some(NullsOrder::Last)),
                    plain("userId"),
                ],
                "[at(sort: Desc, nulls: Last), userId]",
            ),
            (
                "[userId(nulls: First), at(sort: Asc)]",
                vec![
                    field("userId", SortOrder::Asc, Some(NullsOrder::First)),
                    plain("at"),
                ],
                "[userId(nulls: First), at]",
            ),
        ] {
            for attribute in ["index", "unique"] {
                let source = index_schema(&format!(
                    "@@{attribute}({columns}, where: \"id > 0\", type: BTree, map: \"i\")"
                ));
                let schema = parse_schema(&source).unwrap();
                let attr = schema.models["Doc"].get_attribute(attribute).unwrap();
                let value = attr.first_arg().unwrap();
                assert_eq!(value, &AttributeValue::IndexFieldList(expected.clone()));
                assert_eq!(value.index_fields(), Some(expected.clone()));
                assert_eq!(attr.get_arg("map").and_then(|v| v.as_string()), Some("i"));
                let shown: Vec<String> = expected.iter().map(ToString::to_string).collect();
                assert_eq!(format!("[{}]", shown.join(", ")), written);
            }
        }
        // Without options the list is what it always was.
        let schema = parse_schema(&index_schema("@@index([userId, at])")).unwrap();
        assert!(matches!(
            schema.models["Doc"].get_attribute("index").unwrap().first_arg(),
            Some(AttributeValue::FieldRefList(names)) if names.len() == 2
        ));
    }

    /// A unique index on sorted columns is a unique key all the same.
    #[test]
    fn a_unique_with_an_order_is_a_unique_key() {
        let schema = parse_schema(&index_schema("@@unique([userId, at(sort: Desc)])")).unwrap();
        let keys = schema.models["Doc"].unique_key_sets();
        assert!(keys.iter().any(|k| k.fields == ["userId", "at"]));
    }

    /// Mistakes in a column's options name the line and what is expected.
    #[test]
    fn index_column_option_errors() {
        for (attr, message) in [
            (
                "@@index([at(sort: Down)])",
                "unknown `sort: Down` of index column `at` (expected Asc or Desc)",
            ),
            (
                "@@index([at(nulls: NotDistinct)])",
                "unknown `nulls: NotDistinct` of index column `at` (expected First or Last)",
            ),
            (
                "@@index([at(length: 10)])",
                "unknown option `length:` of index column `at` (expected `sort:` or `nulls:`)",
            ),
            (
                "@@index([at(sort: Asc, sort: Desc)])",
                "index column `at` has `sort:` twice",
            ),
            (
                "@@id([id, at(sort: Desc)])",
                "allowed only in the column list of @@index and @@unique, not in `id`",
            ),
            (
                "@@index([at], ops: [at(sort: Desc)])",
                "allowed only in the column list",
            ),
        ] {
            let error = parse_schema(&index_schema(attr)).unwrap_err().to_string();
            assert!(error.contains(message), "{attr}: {error}");
            assert!(error.contains("line 6"), "{attr}: {error}");
        }
    }
}
