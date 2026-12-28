//! Prisma schema parser and converter.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::casing::{Case, Casing};
use once_cell::sync::Lazy;
use regex_lite::Regex;
use smol_str::SmolStr;

use crate::converter::{FieldBuilder, ModelBuilder, SchemaBuilder, dummy_span};
use crate::error::ImportResult;
use crate::prisma::types::*;
use prax_schema::ast::*;

// Pre-compiled regex patterns for better performance
static DATASOURCE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?s)datasource\s+\w+\s*\{[^}]*provider\s*=\s*"([^"]+)"[^}]*url\s*=\s*[^"}]*"([^"]+)""#,
    )
    .unwrap()
});

static MODEL_START_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"model\s+(\w+)\s*\{").unwrap());

// FIELD_RE removed — field parsing now uses split_field_line() for robust handling
// of complex types like Unsupported("vector(1024)")

// DEFAULT_RE and RELATION_RE removed — use extract_paren_content() for nested parens

static MAP_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"@map\("([^"]+)"\)"#).unwrap());

static RELATION_NAME_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"name:\s*"([^"]+)""#).unwrap());

static RELATION_FIELDS_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"fields:\s*\[([^\]]+)\]").unwrap());

static RELATION_REFS_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"references:\s*\[([^\]]+)\]").unwrap());

static MODEL_MAP_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"@@map\("([^"]+)"\)"#).unwrap());

static ENUM_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)enum\s+(\w+)\s*\{([^}]+)\}").unwrap());

/// Parse a Prisma schema from a string.
///
/// Returns the intermediate `PrismaSchema` representation.
pub fn parse_prisma_schema(input: &str) -> ImportResult<PrismaSchema> {
    let mut schema = PrismaSchema {
        datasource: None,
        models: vec![],
        enums: vec![],
    };

    // Parse datasource
    if let Some(datasource) = parse_datasource(input)? {
        schema.datasource = Some(datasource);
    }

    // Parse models
    for model in parse_models(input)? {
        schema.models.push(model);
    }

    // Parse enums
    for enum_def in parse_enums(input)? {
        schema.enums.push(enum_def);
    }

    Ok(schema)
}

/// Parse a Prisma schema from a file.
pub fn parse_prisma_file<P: AsRef<Path>>(path: P) -> ImportResult<PrismaSchema> {
    let content = fs::read_to_string(path)?;
    parse_prisma_schema(&content)
}

/// Convert Prisma schema to Prax schema.
pub fn import_prisma_schema(input: &str) -> ImportResult<Schema> {
    let prisma_schema = parse_prisma_schema(input)?;
    convert_prisma_to_prax(prisma_schema)
}

/// Convert a Prisma schema file to Prax schema.
pub fn import_prisma_schema_file<P: AsRef<Path>>(path: P) -> ImportResult<Schema> {
    let prisma_schema = parse_prisma_file(path)?;
    convert_prisma_to_prax(prisma_schema)
}

/// Parse datasource block.
fn parse_datasource(input: &str) -> ImportResult<Option<PrismaDatasource>> {
    if let Some(caps) = DATASOURCE_RE.captures(input) {
        let provider = caps.get(1).unwrap().as_str().to_string();
        let url_match = caps.get(2).unwrap();

        // The regex captures the bare inner text out of both `url = "literal"`
        // and `url = env("VAR")`. Re-check the text right before the capture
        // for the `env("` wrapper and keep it, so the converter can route the
        // reference to `Datasource::url_env` instead of a literal URL.
        let url = if input[..url_match.start()].trim_end().ends_with("env(\"") {
            format!("env(\"{}\")", url_match.as_str())
        } else {
            url_match.as_str().to_string()
        };

        Ok(Some(PrismaDatasource {
            provider,
            url,
            source_id: None,
        }))
    } else {
        Ok(None)
    }
}

/// Parse all models from the schema using brace-counting to handle nested braces
/// (e.g. `@default(dbgenerated("..."))` contains `}` chars that break simple regex).
fn parse_models(input: &str) -> ImportResult<Vec<PrismaModel>> {
    let mut models = vec![];
    let mut search_from = 0;

    while let Some(caps) = MODEL_START_RE.captures(&input[search_from..]) {
        let m = caps.get(0).unwrap();
        let name = caps.get(1).unwrap().as_str().to_string();
        let brace_start = search_from + m.end(); // position right after '{'

        // Count braces to find the matching close brace
        let mut depth = 1;
        let mut end = brace_start;
        let bytes = input.as_bytes();
        let mut in_string = false;
        while end < bytes.len() && depth > 0 {
            match bytes[end] {
                b'"' if !in_string => in_string = true,
                b'"' if in_string => in_string = false,
                b'{' if !in_string => depth += 1,
                b'}' if !in_string => depth -= 1,
                _ => {}
            }
            if depth > 0 {
                end += 1;
            }
        }

        let body = joined_lines(&input[brace_start..end]);
        let fields = parse_fields(&body)?;
        let attributes = parse_model_attributes(&body)?;
        // `///` lines directly above the `model` keyword document the model.
        let documentation = preceding_docs(input, search_from + m.start());

        models.push(PrismaModel {
            name,
            fields,
            attributes,
            documentation,
            source_id: None,
        });

        search_from = end + 1;
    }

    Ok(models)
}

/// Collect the `///` doc lines directly above the item starting at byte
/// offset `start`, oldest first. Returns `None` when there aren't any.
fn preceding_docs(input: &str, start: usize) -> Option<String> {
    let mut docs = vec![];
    let mut seen_item_line = false;
    for line in input[..start].lines().rev() {
        let line = line.trim();
        // Skip the whitespace-only fragment between the final doc line and
        // the keyword (the keyword's own indentation trails the last \n).
        if line.is_empty() && !seen_item_line {
            continue;
        }
        seen_item_line = true;
        if let Some(doc) = line.strip_prefix("///") {
            docs.push(doc.trim().to_string());
        } else {
            break;
        }
    }
    docs.reverse();
    if docs.is_empty() {
        None
    } else {
        Some(docs.join("\n"))
    }
}

/// `body` with each field or attribute on one line: a line break inside
/// parentheses or brackets is a space, and `//` comments are left out. `///`
/// lines are kept.
fn joined_lines(body: &str) -> String {
    let mut joined = String::with_capacity(body.len());
    let mut depth = 0_usize;
    for line in body.lines() {
        if line.trim_start().starts_with("///") {
            if depth == 0 {
                joined.push_str(line);
                joined.push('\n');
            }
            continue;
        }
        let mut in_string = false;
        let mut escaped = false;
        let mut end = line.len();
        for (i, c) in line.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match c {
                '\\' if in_string => escaped = true,
                '"' => in_string = !in_string,
                '/' if !in_string && line[i..].starts_with("//") => {
                    end = i;
                    break;
                }
                '(' | '[' if !in_string => depth += 1,
                ')' | ']' if !in_string => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        joined.push_str(line[..end].trim_end());
        joined.push(if depth == 0 { '\n' } else { ' ' });
    }
    joined
}

/// Parse fields from model body.
fn parse_fields(body: &str) -> ImportResult<Vec<PrismaField>> {
    let mut fields = vec![];
    let mut pending_docs: Vec<String> = vec![];

    for line in body.lines() {
        let line = line.trim();

        // `///` doc lines attach to the next parsed field.
        if let Some(doc) = line.strip_prefix("///") {
            pending_docs.push(doc.trim().to_string());
            continue;
        }

        if line.starts_with("@@") || line.is_empty() || line.starts_with("//") {
            pending_docs.clear();
            continue;
        }

        if let Some((name, type_str)) = split_field_line(line) {
            let (field_type, is_optional, is_list) = parse_field_type(&type_str)?;
            let attributes = parse_field_attributes(line)?;

            let documentation = if pending_docs.is_empty() {
                None
            } else {
                Some(pending_docs.join("\n"))
            };
            pending_docs.clear();

            fields.push(PrismaField {
                name,
                field_type,
                is_optional,
                is_list,
                attributes,
                documentation,
            });
        }
    }

    Ok(fields)
}

/// Extract the content inside balanced parentheses after a given prefix.
///
/// Given `line = "... @default(dbgenerated(\"...\")) @map..."` and `prefix = "@default"`,
/// returns `Some("dbgenerated(\"...\")")`.
fn extract_paren_content<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let start = line.find(prefix)?;
    let after_prefix = &line[start + prefix.len()..];
    if !after_prefix.starts_with('(') {
        return None;
    }
    let mut depth = 0;
    let mut in_string = false;
    for (i, c) in after_prefix.char_indices() {
        match c {
            '"' => in_string = !in_string,
            '(' if !in_string => depth += 1,
            ')' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(&after_prefix[1..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Split a Prisma field line into (field_name, type_string).
///
/// Handles standard types (`String`, `Int?`, `Post[]`) and complex types
/// like `Unsupported("vector(1024)")`.
fn split_field_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();

    // Skip lines that start with @ (model-level attributes) or /// (docs)
    if trimmed.starts_with('@') || trimmed.starts_with("///") {
        return None;
    }

    // First token is the field name (must be a word char)
    let mut chars = trimmed.chars().peekable();
    let name: String = chars
        .by_ref()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        return None;
    }

    // Skip whitespace
    let rest: String = chars.collect();
    let rest = rest.trim_start();

    // Second token is the type. Handle Unsupported("...") specially.
    let type_str = if rest.starts_with("Unsupported(") {
        // Consume until matching close paren, accounting for nested parens and quotes
        let mut depth = 0;
        let mut in_string = false;
        let mut end = 0;
        for (i, c) in rest.char_indices() {
            match c {
                '"' => in_string = !in_string,
                '(' if !in_string => depth += 1,
                ')' if !in_string => {
                    depth -= 1;
                    if depth == 0 {
                        end = i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        &rest[..end]
    } else {
        // Standard type: word chars, [], ?
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '@')
            .unwrap_or(rest.len());
        &rest[..end]
    };

    if type_str.is_empty() {
        return None;
    }

    Some((name, type_str.to_string()))
}

/// Parse field type and modifiers.
fn parse_field_type(type_str: &str) -> ImportResult<(PrismaFieldType, bool, bool)> {
    let is_optional = type_str.contains('?');
    let is_list = type_str.contains("[]");
    let base_type = type_str.replace('?', "").replace("[]", "");

    let field_type = if base_type.starts_with("Unsupported(") {
        // Extract the inner type string: Unsupported("vector(1024)") → "vector(1024)"
        let inner = base_type
            .strip_prefix("Unsupported(\"")
            .and_then(|s| s.strip_suffix("\")"))
            .unwrap_or(&base_type);
        PrismaFieldType::Custom(format!("Unsupported:{}", inner))
    } else {
        match base_type.as_str() {
            "String" => PrismaFieldType::String,
            "Boolean" => PrismaFieldType::Boolean,
            "Int" => PrismaFieldType::Int,
            "BigInt" => PrismaFieldType::BigInt,
            "Float" => PrismaFieldType::Float,
            "Decimal" => PrismaFieldType::Decimal,
            "DateTime" => PrismaFieldType::DateTime,
            "Json" => PrismaFieldType::Json,
            "Bytes" => PrismaFieldType::Bytes,
            custom => PrismaFieldType::Custom(custom.to_string()),
        }
    };

    Ok((field_type, is_optional, is_list))
}

/// Parse field attributes.
fn parse_field_attributes(line: &str) -> ImportResult<Vec<PrismaFieldAttribute>> {
    let mut attributes = vec![];

    if line.contains("@id") {
        attributes.push(PrismaFieldAttribute::Id);
    }

    if line.contains("@unique") {
        let mut map = None;
        let mut descending = false;
        for arg in split_top_level(extract_paren_content(line, "@unique").unwrap_or_default()) {
            match arg.split_once(':').map(|(k, v)| (k.trim(), v.trim())) {
                Some(("map", name)) => map = Some(strip_wrapping_quotes(name)),
                Some(("sort", order)) => descending = order == "Desc",
                _ => {}
            }
        }
        attributes.push(PrismaFieldAttribute::Unique { map, descending });
    }

    if line.contains("@updatedAt") {
        attributes.push(PrismaFieldAttribute::UpdatedAt);
    }

    // Parse @default — use paren-aware extraction for nested calls like dbgenerated("...")
    if let Some(default_val) = extract_paren_content(line, "@default") {
        let default = if default_val.contains('(') {
            // Function call: now(), uuid(), dbgenerated("..."), autoincrement()
            // Store the full expression including args for dbgenerated
            PrismaDefaultValue::Function(default_val.to_string())
        } else {
            PrismaDefaultValue::Literal(default_val.to_string())
        };
        attributes.push(PrismaFieldAttribute::Default(default));
    }

    // Parse @map
    if let Some(caps) = MAP_RE.captures(line) {
        let map_val = caps.get(1).unwrap().as_str().to_string();
        attributes.push(PrismaFieldAttribute::Map(map_val));
    }

    // Parse @relation
    if line.contains("@relation") {
        let relation = parse_relation_attribute(line)?;
        attributes.push(relation);
    }

    Ok(attributes)
}

/// Parse @relation attribute.
fn parse_relation_attribute(line: &str) -> ImportResult<PrismaFieldAttribute> {
    if let Some(args) = extract_paren_content(line, "@relation") {
        let name = extract_relation_name(args);
        let fields = extract_relation_fields(args);
        let references = extract_relation_references(args);
        let on_delete = extract_relation_action(args, "onDelete");
        let on_update = extract_relation_action(args, "onUpdate");
        let map = extract_relation_map(args);

        Ok(PrismaFieldAttribute::Relation {
            name,
            fields,
            references,
            on_delete,
            on_update,
            map,
        })
    } else {
        Ok(PrismaFieldAttribute::Relation {
            name: None,
            fields: None,
            references: None,
            on_delete: None,
            on_update: None,
            map: None,
        })
    }
}

fn extract_relation_name(args: &str) -> Option<String> {
    // Try named syntax first: name: "RelationName"
    if let Some(caps) = RELATION_NAME_RE.captures(args) {
        return caps.get(1).map(|m| m.as_str().to_string());
    }
    // Try positional syntax: first arg is a quoted string before any named args
    // e.g. @relation("batch_file", fields: [...])
    let inside = args.trim().strip_prefix('"')?;
    let end = inside.find('"')?;
    Some(inside[..end].to_string())
}

fn extract_relation_fields(args: &str) -> Option<Vec<String>> {
    RELATION_FIELDS_RE.captures(args).map(|caps| {
        caps.get(1)
            .unwrap()
            .as_str()
            .split(',')
            .map(|s| s.trim().to_string())
            .collect()
    })
}

fn extract_relation_references(args: &str) -> Option<Vec<String>> {
    RELATION_REFS_RE.captures(args).map(|caps| {
        caps.get(1)
            .unwrap()
            .as_str()
            .split(',')
            .map(|s| s.trim().to_string())
            .collect()
    })
}

fn extract_relation_action(args: &str, action: &str) -> Option<String> {
    let pattern = format!(r"{}:\s*(\w+)", action);
    let re = Regex::new(&pattern).unwrap();
    re.captures(args)
        .and_then(|caps| caps.get(1).map(|m| m.as_str().to_string()))
}

fn extract_relation_map(args: &str) -> Option<String> {
    let re = Regex::new(r#"map:\s*"([^"]+)""#).unwrap();
    re.captures(args)
        .and_then(|caps| caps.get(1).map(|m| m.as_str().to_string()))
}

/// The arguments of `@@id`, `@@unique` or `@@index`.
struct KeyArgs {
    fields: Vec<PrismaIndexField>,
    name: Option<String>,
    map: Option<String>,
}

/// The arguments of `attribute` (`@@index`, ...) when `line` is one:
/// `@@index([userId, createdAt(sort: Desc)], map: "...")`, the fields first
/// or as `fields:`.
fn parse_key_attribute(line: &str, attribute: &str) -> Option<KeyArgs> {
    if !line.starts_with(attribute) {
        return None;
    }
    let mut fields = None;
    let mut name = None;
    let mut map = None;
    for arg in split_top_level(extract_paren_content(line, attribute)?) {
        let (key, value) = match arg.split_once(':') {
            Some((key, value)) if !arg.starts_with('[') => (key.trim(), value.trim()),
            _ => ("fields", arg),
        };
        match key {
            "fields" => fields = Some(parse_index_fields(value)?),
            "name" => name = Some(strip_wrapping_quotes(value)),
            "map" => map = Some(strip_wrapping_quotes(value)),
            _ => {}
        }
    }
    Some(KeyArgs {
        fields: fields?,
        name,
        map,
    })
}

/// The fields of `[a, b(sort: Desc)]`.
fn parse_index_fields(list: &str) -> Option<Vec<PrismaIndexField>> {
    let inner = list.strip_prefix('[')?.strip_suffix(']')?;
    let fields = split_top_level(inner)
        .into_iter()
        .map(|field| {
            let (name, options) = field.split_once('(').unwrap_or((field, ""));
            let options = options.strip_suffix(')').unwrap_or(options);
            let descending = split_top_level(options).into_iter().any(|option| {
                option
                    .split_once(':')
                    .is_some_and(|(key, value)| key.trim() == "sort" && value.trim() == "Desc")
            });
            PrismaIndexField {
                name: name.trim().to_string(),
                descending,
            }
        })
        .collect();
    Some(fields)
}

/// `text` split at the commas outside brackets, parentheses and strings,
/// each part trimmed, empty ones left out.
fn split_top_level(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut in_string = false;
    let mut start = 0;
    for (i, c) in text.char_indices() {
        match c {
            '"' => in_string = !in_string,
            '(' | '[' if !in_string => depth += 1,
            ')' | ']' if !in_string => depth -= 1,
            ',' if !in_string && depth == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect()
}

/// Parse model-level attributes.
fn parse_model_attributes(body: &str) -> ImportResult<Vec<PrismaModelAttribute>> {
    let mut attributes = vec![];

    for line in body.lines() {
        let line = line.trim();

        if let Some(KeyArgs { fields, map, .. }) = parse_key_attribute(line, "@@id") {
            let fields = fields.into_iter().map(|f| f.name).collect();
            attributes.push(PrismaModelAttribute::Id { fields, map });
        }
        if let Some(KeyArgs { fields, name, map }) = parse_key_attribute(line, "@@unique") {
            attributes.push(PrismaModelAttribute::Unique { fields, name, map });
        }
        if let Some(KeyArgs { fields, name, map }) = parse_key_attribute(line, "@@index") {
            attributes.push(PrismaModelAttribute::Index { fields, name, map });
        }

        // Parse @@map
        if line.starts_with("@@map")
            && let Some(caps) = MODEL_MAP_RE.captures(line)
        {
            let map_val = caps.get(1).unwrap().as_str().to_string();
            attributes.push(PrismaModelAttribute::Map(map_val));
        }
    }

    Ok(attributes)
}

/// Parse enums from the schema.
fn parse_enums(input: &str) -> ImportResult<Vec<PrismaEnum>> {
    let mut enums = vec![];

    for caps in ENUM_RE.captures_iter(input) {
        let name = caps.get(1).unwrap().as_str().to_string();
        let body = caps.get(2).unwrap().as_str();
        // `///` lines directly above the `enum` keyword document the enum.
        let documentation = preceding_docs(input, caps.get(0).unwrap().start());

        let values = body
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with("//"))
            .map(|l| l.to_string())
            .collect();

        enums.push(PrismaEnum {
            name,
            values,
            documentation,
            source_id: None,
        });
    }

    Ok(enums)
}

/// Convert Prisma schema to Prax schema.
///
/// Translates `PrismaSourceId(n)` provenance onto each emitted Prax item as
/// `prax_schema::SourceId(n)` so a downstream emitter can bucket the merged
/// schema by source file.
pub(crate) fn convert_prisma_to_prax(prisma_schema: PrismaSchema) -> ImportResult<Schema> {
    let mut builder = SchemaBuilder::new();

    // Convert datasource (with provenance)
    let ds_source = prisma_schema.datasource.as_ref().and_then(|d| d.source_id);
    if let Some(datasource) = prisma_schema.datasource {
        // Prax speaks to CockroachDB as PostgreSQL, whose protocol it uses.
        let provider = match datasource.provider.as_str() {
            "cockroachdb" => "postgresql".to_string(),
            _ => datasource.provider,
        };
        builder = builder.with_datasource(provider, datasource.url)?;
    }

    // Convert models, carrying source provenance
    for model in prisma_schema.models {
        let sid = model.source_id;
        let mut prax_model = convert_model(model)?;
        if let Some(s) = sid {
            prax_model.source_id = Some(prax_schema::SourceId(s.0));
        }
        builder.add_model(prax_model);
    }

    // Convert enums, carrying source provenance
    for enum_def in prisma_schema.enums {
        let sid = enum_def.source_id;
        let mut prax_enum = convert_enum(enum_def);
        if let Some(s) = sid {
            prax_enum.source_id = Some(prax_schema::SourceId(s.0));
        }
        builder.add_enum(prax_enum);
    }

    let mut schema = builder.build();
    if let (Some(ds), Some(s)) = (schema.datasource.as_mut(), ds_source) {
        ds.source_id = Some(prax_schema::SourceId(s.0));
    }

    Ok(schema)
}

/// Convert a Prisma model to a Prax model.
fn convert_model(model: PrismaModel) -> ImportResult<Model> {
    let mut model_builder = ModelBuilder::new(&model.name);

    // Carry `///` doc comments over to the Prax model.
    if let Some(doc) = &model.documentation {
        model_builder = model_builder.with_documentation(doc.clone());
    }

    // Check for @@map attribute
    for attr in &model.attributes {
        if let PrismaModelAttribute::Map(table_name) = attr {
            model_builder = model_builder.with_db_name(table_name);
        }
    }

    // Build field name mapping: prisma_name → prax_name (snake_case / @map col)
    let field_name_map: HashMap<String, String> = model
        .fields
        .iter()
        .map(|f| {
            let prax_name = f
                .attributes
                .iter()
                .find_map(|a| {
                    if let PrismaFieldAttribute::Map(col) = a {
                        Some(col.clone())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| f.name.to_case(Case::Snake));
            (f.name.clone(), prax_name)
        })
        .collect();

    // Convert fields. A field's `@unique(sort: Desc)`, which a Prax field
    // cannot have, is an `@@unique` of the model.
    for field in model.fields {
        for attr in &field.attributes {
            if let PrismaFieldAttribute::Unique {
                map,
                descending: true,
            } = attr
            {
                let key = PrismaIndexField {
                    name: field.name.clone(),
                    descending: true,
                };
                model_builder.add_unique(
                    index_fields(vec![key], &field_name_map),
                    None,
                    map.clone(),
                );
            }
        }
        let prax_field = convert_field(field, &field_name_map)?;
        model_builder.add_field(prax_field);
    }

    // Convert model attributes, remapping field references to snake_case
    for attr in model.attributes {
        match attr {
            PrismaModelAttribute::Unique { fields, name, map } => {
                model_builder.add_unique(index_fields(fields, &field_name_map), name, map);
            }
            PrismaModelAttribute::Index { fields, name, map } => {
                model_builder.add_index(index_fields(fields, &field_name_map), name, map);
            }
            PrismaModelAttribute::Map(_) => {
                // Already handled above
            }
            PrismaModelAttribute::Id { fields, map } => {
                let mapped: Vec<String> = fields
                    .into_iter()
                    .map(|f| remap_field_name(&f, &field_name_map))
                    .collect();
                // Composite primary key → model-level @@id([...]), not a
                // @@unique(name: "PRIMARY") stand-in.
                model_builder.add_id(mapped, map);
            }
        }
    }

    Ok(model_builder.build())
}

/// `fields` under their Prax names, with their sort order.
fn index_fields(fields: Vec<PrismaIndexField>, map: &HashMap<String, String>) -> Vec<IndexField> {
    fields
        .into_iter()
        .map(|field| {
            let order = IndexOrder {
                sort: if field.descending {
                    SortOrder::Desc
                } else {
                    SortOrder::Asc
                },
                nulls: None,
            };
            IndexField::with_order(remap_field_name(&field.name, map), order)
        })
        .collect()
}

/// Remap a Prisma field name to its Prax equivalent using the field name map.
fn remap_field_name(prisma_name: &str, map: &HashMap<String, String>) -> String {
    map.get(prisma_name)
        .cloned()
        .unwrap_or_else(|| prisma_name.to_case(Case::Snake))
}

/// Convert a Prisma field to a Prax field.
fn convert_field(
    field: PrismaField,
    field_name_map: &HashMap<String, String>,
) -> ImportResult<Field> {
    let (prax_type, modifier) =
        convert_field_type(&field.field_type, field.is_optional, field.is_list)?;

    // Determine the Prax field name: use @map column name if present, else snake_case
    let prax_name = field_name_map
        .get(&field.name)
        .cloned()
        .unwrap_or_else(|| field.name.to_case(Case::Snake));

    let mut field_builder = FieldBuilder::new(&prax_name, prax_type, modifier);

    // Carry `///` doc comments over to the Prax field.
    if let Some(doc) = field.documentation {
        field_builder = field_builder.with_documentation(doc);
    }

    // Convert field attributes
    for attr in field.attributes {
        match attr {
            PrismaFieldAttribute::Id => {
                field_builder = field_builder.with_id();
            }
            // One with an order is the model's (see [`convert_model`]).
            PrismaFieldAttribute::Unique {
                descending: true, ..
            } => {}
            PrismaFieldAttribute::Unique { map, .. } => {
                field_builder = field_builder.with_unique_named(map);
            }
            PrismaFieldAttribute::Default(default_val) => match default_val {
                PrismaDefaultValue::Function(ref func)
                    if func == "autoincrement()" || func == "autoincrement" =>
                {
                    // Prisma @default(autoincrement()) → Prax @auto
                    field_builder = field_builder.with_auto();
                }
                _ => {
                    let prax_default = convert_default_value(default_val);
                    field_builder = field_builder.with_default(prax_default);
                }
            },
            PrismaFieldAttribute::Map(_) => {
                // Prax field name is already the column name — no @map needed
            }
            PrismaFieldAttribute::UpdatedAt => {
                // Prisma @updatedAt → Prax @updated_at
                field_builder = field_builder.with_updated_at();
            }
            PrismaFieldAttribute::Relation {
                name,
                fields,
                references,
                on_delete,
                on_update,
                map,
            } => {
                if let (Some(fk_fields), Some(ref_fields)) = (fields, references) {
                    // Remap field references from camelCase to snake_case
                    let mapped_fields: Vec<String> = fk_fields
                        .into_iter()
                        .map(|f| remap_field_name(&f, field_name_map))
                        .collect();
                    let mapped_refs: Vec<String> = ref_fields
                        .into_iter()
                        .map(|f| remap_field_name(&f, field_name_map))
                        .collect();
                    field_builder = field_builder.with_relation(
                        name,
                        mapped_fields,
                        mapped_refs,
                        on_delete,
                        on_update,
                        map,
                    );
                }
            }
        }
    }

    Ok(field_builder.build())
}

/// Convert Prisma field type to Prax field type and modifier.
fn convert_field_type(
    field_type: &PrismaFieldType,
    is_optional: bool,
    is_list: bool,
) -> ImportResult<(FieldType, TypeModifier)> {
    let base_type = match field_type {
        PrismaFieldType::String => FieldType::Scalar(ScalarType::String),
        PrismaFieldType::Boolean => FieldType::Scalar(ScalarType::Boolean),
        PrismaFieldType::Int => FieldType::Scalar(ScalarType::Int),
        PrismaFieldType::BigInt => FieldType::Scalar(ScalarType::BigInt),
        PrismaFieldType::Float => FieldType::Scalar(ScalarType::Float),
        PrismaFieldType::Decimal => FieldType::Scalar(ScalarType::Decimal),
        PrismaFieldType::DateTime => FieldType::Scalar(ScalarType::DateTime),
        PrismaFieldType::Json => FieldType::Scalar(ScalarType::Json),
        PrismaFieldType::Bytes => FieldType::Scalar(ScalarType::Bytes),
        PrismaFieldType::Custom(name) => {
            if let Some(inner) = name.strip_prefix("Unsupported:") {
                // Prisma's `Unsupported("vector(1024)")` escape hatch is the
                // standard way to get a pgvector column through a Prisma
                // schema. Prax models the pgvector extension natively as
                // `ScalarType::Vector(Option<u32>)` — translate the common
                // `vector(N)` / `halfvec(N)` / `sparsevec(N)` / `bit(N)`
                // shapes into first-class scalars so the round-trip yields a
                // valid Prax schema instead of raw `vector(1024)` text.
                if let Some(scalar) = parse_pgvector_unsupported(inner) {
                    FieldType::Scalar(scalar)
                } else {
                    FieldType::Unsupported(SmolStr::from(inner))
                }
            } else {
                // Could be an enum or a relation
                FieldType::Model(SmolStr::from(name.as_str()))
            }
        }
    };

    let modifier = match (is_optional, is_list) {
        (true, true) => TypeModifier::OptionalList,
        (false, true) => TypeModifier::List,
        (true, false) => TypeModifier::Optional,
        (false, false) => TypeModifier::Required,
    };

    Ok((base_type, modifier))
}

/// Parse a pgvector type inside Prisma's `Unsupported("...")` payload.
/// Returns `None` for anything that isn't a recognized pgvector shape.
fn parse_pgvector_unsupported(inner: &str) -> Option<ScalarType> {
    let trimmed = inner.trim();
    let (name, rest) = match trimmed.find('(') {
        Some(pos) => (&trimmed[..pos], &trimmed[pos..]),
        None => (trimmed, ""),
    };
    let dim = if rest.is_empty() {
        None
    } else {
        let stripped = rest.trim_start_matches('(').trim_end_matches(')').trim();
        stripped.parse::<u32>().ok()
    };
    match name.trim().to_lowercase().as_str() {
        "vector" => Some(ScalarType::Vector(dim)),
        "halfvec" => Some(ScalarType::HalfVector(dim)),
        "sparsevec" => Some(ScalarType::SparseVector(dim)),
        "bit" => Some(ScalarType::Bit(dim)),
        _ => None,
    }
}

/// Convert Prisma default value to Prax attribute value.
fn convert_default_value(default: PrismaDefaultValue) -> AttributeValue {
    match default {
        PrismaDefaultValue::Literal(val) => {
            // `val` is the raw text between `@default(` and `)` in the Prisma
            // source. Classify on shape:
            //   - `"standard"`      → String (strip the outer quotes — the
            //                         emitter re-quotes on output)
            //   - `PENDING`         → Ident (bare identifier → enum variant)
            //   - `42`, `3.14`      → numeric
            //   - `true`/`false`    → Boolean
            // Emitting a bare ident as `AttributeValue::String` was producing
            // `@default("PENDING")` on enum-typed fields, which Prax rejects
            // because an enum default must be an ident.
            let trimmed = val.trim();
            if trimmed == "true" {
                AttributeValue::Boolean(true)
            } else if trimmed == "false" {
                AttributeValue::Boolean(false)
            } else if let Ok(n) = trimmed.parse::<i64>() {
                AttributeValue::Int(n)
            } else if let Ok(f) = trimmed.parse::<f64>() {
                AttributeValue::Float(f)
            } else if trimmed.starts_with('"') && trimmed.ends_with('"') {
                AttributeValue::String(strip_wrapping_quotes(trimmed))
            } else {
                AttributeValue::Ident(SmolStr::from(trimmed))
            }
        }
        PrismaDefaultValue::Function(func) => {
            // Parse "funcName(args)" into name and arguments. The arg body is
            // also raw Prisma source (e.g. `dbgenerated("uuid_to_text(id)")`
            // arrives as `"uuid_to_text(id)"` including the quotes) and needs
            // the same unwrap before stashing in `AttributeValue::String`.
            if let Some(paren_pos) = func.find('(') {
                let name = &func[..paren_pos];
                let args_str = func[paren_pos + 1..].trim_end_matches(')');
                let args = if args_str.is_empty() {
                    vec![]
                } else {
                    vec![AttributeValue::String(strip_wrapping_quotes(args_str))]
                };
                AttributeValue::Function(SmolStr::from(name), args)
            } else {
                AttributeValue::Function(SmolStr::from(func.as_str()), vec![])
            }
        }
    }
}

/// Strip a single pair of matching surrounding double-quotes, if present.
/// Called on raw bytes extracted from Prisma source (between `@default(` and `)`
/// or inside `dbgenerated(...)`) before the text gets re-quoted by the emitter.
fn strip_wrapping_quotes(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// Convert a Prisma enum to a Prax enum.
fn convert_enum(enum_def: PrismaEnum) -> Enum {
    let mut prax_enum = Enum::new(Ident::new(&enum_def.name, dummy_span()), dummy_span());

    for raw_line in enum_def.values {
        let line = raw_line.trim();

        // Block attributes (`@@map("...")`) belong to the enum itself. Any
        // other `@@` attribute has no Prax equivalent and is dropped.
        if line.starts_with("@@") {
            if let Some(caps) = MODEL_MAP_RE.captures(line) {
                let db_name = caps.get(1).unwrap().as_str().to_string();
                prax_enum.attributes.push(Attribute {
                    name: Ident::new("map", dummy_span()),
                    args: vec![AttributeArg::positional(
                        AttributeValue::String(db_name),
                        dummy_span(),
                    )],
                    span: dummy_span(),
                });
            }
            continue;
        }

        // The variant name is the first whitespace-delimited token; a
        // trailing `@map("...")` becomes the variant's map attribute.
        let Some(variant_name) = line.split_whitespace().next() else {
            continue;
        };
        let mut attributes = vec![];
        if let Some(caps) = MAP_RE.captures(line) {
            let db_value = caps.get(1).unwrap().as_str().to_string();
            attributes.push(Attribute {
                name: Ident::new("map", dummy_span()),
                args: vec![AttributeArg::positional(
                    AttributeValue::String(db_value),
                    dummy_span(),
                )],
                span: dummy_span(),
            });
        }

        prax_enum.variants.push(EnumVariant {
            name: Ident::new(variant_name, dummy_span()),
            attributes,
            documentation: None,
            span: dummy_span(),
        });
    }

    if let Some(doc) = enum_def.documentation {
        prax_enum.documentation = Some(Documentation::new(doc, dummy_span()));
    }

    prax_enum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple_model() {
        let schema = r#"
        model User {
            id    Int    @id @default(autoincrement())
            email String @unique
            name  String?
        }
        "#;

        let result = parse_prisma_schema(schema);
        assert!(result.is_ok());

        let prisma_schema = result.unwrap();
        assert_eq!(prisma_schema.models.len(), 1);
        assert_eq!(prisma_schema.models[0].fields.len(), 3);
    }

    #[test]
    fn test_import_simple_model() {
        let schema = r#"
        model User {
            id    Int    @id @default(autoincrement())
            email String @unique
        }
        "#;

        let result = import_prisma_schema(schema);
        assert!(result.is_ok());

        let prax_schema = result.unwrap();
        assert_eq!(prax_schema.models.len(), 1);
    }

    fn first_model(schema: &prax_schema::Schema) -> &prax_schema::Model {
        schema
            .models
            .values()
            .next()
            .expect("schema has at least one model")
    }

    fn default_attribute_value(model: &prax_schema::Model, field_name: &str) -> AttributeValue {
        let field = model
            .fields
            .get(field_name)
            .unwrap_or_else(|| panic!("field {field_name} not found"));
        field
            .attributes
            .iter()
            .find(|a| a.name.as_str() == "default")
            .and_then(|a| a.args.first())
            .map(|arg| arg.value.clone())
            .unwrap_or_else(|| panic!("field {field_name} has no @default"))
    }

    #[test]
    fn import_strips_prisma_source_quotes_from_string_defaults() {
        // Prisma source `@default("standard")` used to round-trip as
        // `@default(""standard"")` in the Prax emitter because the raw
        // quote characters were stored inside the AttributeValue::String
        // payload and then re-quoted by the text emitter.
        let schema = r#"
        model ApiIntegration {
            id               Int    @id @default(autoincrement())
            integration_type String @default("standard")
            role             String @default("editor")
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let model = first_model(&prax_schema);

        assert_eq!(
            default_attribute_value(model, "integration_type"),
            AttributeValue::String("standard".to_string()),
        );
        assert_eq!(
            default_attribute_value(model, "role"),
            AttributeValue::String("editor".to_string()),
        );
    }

    #[test]
    fn import_strips_prisma_source_quotes_from_dbgenerated_args() {
        // `dbgenerated("uuid_to_text(id)")` used to be stored with the Prisma
        // source quotes inside the `Function` arg payload, producing
        // `dbgenerated(""uuid_to_text(id)"")` in the output.
        let schema = r#"
        model Orders {
            id      String  @id
            id_uuid String? @default(dbgenerated("uuid_to_text(id)"))
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let model = first_model(&prax_schema);

        match default_attribute_value(model, "id_uuid") {
            AttributeValue::Function(name, args) => {
                assert_eq!(name.as_str(), "dbgenerated");
                assert_eq!(
                    args,
                    vec![AttributeValue::String("uuid_to_text(id)".to_string())],
                );
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn import_emits_bare_identifier_defaults_as_ident_not_string() {
        // Prisma enum defaults appear in source as bare identifiers
        // (`@default(PENDING)`). The importer used to stash them as
        // `AttributeValue::String("PENDING")`, which the emitter then printed
        // as `@default("PENDING")` — a string literal, which Prax rejects on an
        // enum-typed field. Enum defaults must round-trip as bare idents.
        let schema = r#"
        enum OcrStatus {
            PENDING
            COMPLETE
        }

        model Job {
            id     String    @id
            status OcrStatus @default(PENDING)
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let model = first_model(&prax_schema);

        assert_eq!(
            default_attribute_value(model, "status"),
            AttributeValue::Ident("PENDING".into()),
        );
    }

    #[test]
    fn import_maps_unsupported_pgvector_to_scalar_vector() {
        // Prisma can't express pgvector natively, so projects write it as
        // `Unsupported("vector(1024)")`. The importer must translate the
        // common pgvector shapes (vector/halfvec/sparsevec/bit) into
        // `ScalarType::Vector(…)` etc. so the output round-trips through the
        // Prax parser. The old behavior wrote a raw `vector(1024)` field type
        // which the parser rejected.
        let schema = r#"
        model Rag {
            id              String                        @id
            vec_embedding   Unsupported("vector(1024)")
            half_embedding  Unsupported("halfvec(768)")
            sparse_features Unsupported("sparsevec(10000)")
            bit_hash        Unsupported("bit(256)")
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let model = first_model(&prax_schema);

        assert_eq!(
            model.fields.get("vec_embedding").unwrap().field_type,
            FieldType::Scalar(ScalarType::Vector(Some(1024))),
        );
        assert_eq!(
            model.fields.get("half_embedding").unwrap().field_type,
            FieldType::Scalar(ScalarType::HalfVector(Some(768))),
        );
        assert_eq!(
            model.fields.get("sparse_features").unwrap().field_type,
            FieldType::Scalar(ScalarType::SparseVector(Some(10000))),
        );
        assert_eq!(
            model.fields.get("bit_hash").unwrap().field_type,
            FieldType::Scalar(ScalarType::Bit(Some(256))),
        );
    }

    #[test]
    fn import_preserves_json_literal_defaults_without_stripping() {
        // `@default("[]")` is a JSON literal, not a bare identifier — the emitter
        // still wraps it in quotes on output, so the stored value must NOT
        // include the surrounding quotes.
        let schema = r#"
        model Doc {
            id                String @id
            illegible_pages   Json   @default("[]")
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let model = first_model(&prax_schema);

        assert_eq!(
            default_attribute_value(model, "illegible_pages"),
            AttributeValue::String("[]".to_string()),
        );
    }

    #[test]
    fn import_maps_composite_id_to_model_level_id_attribute() {
        // `@@id([a, b])` used to be imported as `@@unique([a, b], name:
        // "PRIMARY")`, silently dropping primary-key semantics. Prax supports
        // a model-level `@@id`, so composite keys must round-trip as one.
        let schema = r#"
        model PostTag {
            postId Int
            tagId  Int

            @@id([postId, tagId])
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let model = first_model(&prax_schema);

        let id_attr = model
            .get_attribute("id")
            .expect("model should carry a model-level @@id");
        match id_attr.first_arg() {
            Some(AttributeValue::FieldRefList(refs)) => {
                let names: Vec<&str> = refs.iter().map(|r| r.as_str()).collect();
                assert_eq!(names, ["post_id", "tag_id"]);
            }
            other => panic!("expected FieldRefList, got {:?}", other),
        }
        assert!(
            !model.has_attribute("unique"),
            "@@id must not be lowered to @@unique"
        );
    }

    /// A field's `@unique` keeps its `map:`; one with an order, which a
    /// field cannot have, becomes an `@@unique`. Either may span lines.
    #[test]
    fn import_keeps_a_field_uniques_options() {
        let named = Some("post_title");
        // (as written, the field's `map:`, the model's, when each has one)
        for (unique, field, model) in [
            ("@unique", Some(None), None),
            ("@unique(sort: Asc)", Some(None), None),
            ("@unique(map: \"post_title\")", Some(named), None),
            ("@unique(sort: Desc)", None, Some(None)),
            (
                "@unique(map: \"post_title\", sort: Desc)",
                None,
                Some(named),
            ),
            (
                "@unique(\n    map: \"post_title\", // the (old name\n    sort: Desc\n  )",
                None,
                Some(named),
            ),
        ] {
            let source = format!("model Post {{\n  id Int @id\n  title String {unique}\n}}\n");
            let schema = import_prisma_schema(&source).expect("import should succeed");
            let post = first_model(&schema);
            assert_eq!(post.fields.len(), 2, "{unique}");
            let map = |attribute: Option<&Attribute>| {
                attribute.map(|a| {
                    a.get_arg("map")
                        .and_then(|v| v.as_string())
                        .map(str::to_string)
                })
            };
            let expected = |map: Option<Option<&str>>| map.map(|m| m.map(str::to_string));
            let title = post.get_field("title").unwrap().get_attribute("unique");
            assert_eq!(map(title), expected(field), "{unique}");
            let key = post.get_attribute("unique");
            assert_eq!(map(key), expected(model), "{unique}");
            if model.is_some() {
                let AttributeValue::IndexFieldList(fields) = &key_attribute(&source, "unique")[0].1
                else {
                    panic!("{key:?}");
                };
                assert_eq!(fields[0].order().sort, SortOrder::Desc, "{unique}");
            }
        }
    }

    /// An attribute's arguments may span lines, with comments among them.
    #[test]
    fn import_reads_multi_line_attributes() {
        let source = "model Post {\n  id Int @id // the (key\n  userId Int\n  \
                      url String @default(\"http://x\") /// not (a doc\n  at DateTime\n  \
                      user User @relation(\n    fields: [userId],\n    references: [id]\n  )\n\n  \
                      @@index([\n    userId, // who\n    at(sort: Desc)\n  ], \
                      map: \"post_recent\")\n  @@map(\"posts\")\n}\n";
        let schema = import_prisma_schema(source).expect("import should succeed");
        let post = first_model(&schema);
        assert_eq!(post.fields.len(), 5, "{:?}", post.fields.keys());
        assert_eq!(post.table_name(), "posts");
        let user = post.get_field("user").unwrap().extract_attributes();
        assert_eq!(user.relation.unwrap().fields, ["user_id"]);
        assert_eq!(
            default_attribute_value(post, "url"),
            AttributeValue::String("http://x".to_string())
        );
        let index = key_attribute(source, "index");
        let AttributeValue::IndexFieldList(fields) = &index[0].1 else {
            panic!("{index:?}");
        };
        assert_eq!(fields.len(), 2);
    }

    /// The arguments of model-level attribute `name`, as a schema writes them.
    fn key_attribute(source: &str, name: &str) -> Vec<(Option<String>, AttributeValue)> {
        let schema = import_prisma_schema(source).expect("import should succeed");
        let attribute = first_model(&schema)
            .get_attribute(name)
            .unwrap_or_else(|| panic!("no @@{name}"))
            .clone();
        attribute
            .args
            .into_iter()
            .map(|a| (a.name.map(|n| n.as_str().to_string()), a.value))
            .collect()
    }

    /// `@@index` and `@@unique` keep a field's sort order and `map:`; the
    /// field used to become one named `created_at(sort:_desc)`.
    #[test]
    fn import_keeps_index_sort_orders_and_map() {
        for name in ["index", "unique"] {
            let args = key_attribute(
                &format!(
                    "model Post {{\n  id Int @id\n  userId Int\n  createdAt DateTime\n\n  \
                     @@{name}([userId, createdAt(sort: Desc)], map: \"post_recent\")\n}}\n"
                ),
                name,
            );
            let AttributeValue::IndexFieldList(fields) = &args[0].1 else {
                panic!("expected an ordered field list, got {:?}", args[0]);
            };
            let shown: Vec<String> = fields.iter().map(ToString::to_string).collect();
            assert_eq!(shown, ["user_id", "created_at(sort: Desc)"]);
            assert_eq!(
                args[1..],
                [(
                    Some("map".to_string()),
                    AttributeValue::String("post_recent".to_string())
                )]
            );
        }
    }

    /// Other field options are left out, not read as part of the name or as
    /// fields of their own; `fields:` may be named; a plain list stays one.
    #[test]
    fn import_reads_index_fields_in_every_form() {
        for list in [
            "([title(length: 100, sort: Asc), body(ops: raw(\"a, b\"))], type: Gin)",
            "(fields: [title, body])",
            "([title,body,])",
        ] {
            let args = key_attribute(
                &format!(
                    "model Post {{\n  id Int @id\n  title String\n  body String\n\n  \
                     @@index{list}\n}}\n"
                ),
                "index",
            );
            assert_eq!(
                args,
                [(
                    None,
                    AttributeValue::FieldRefList(vec!["title".into(), "body".into()])
                )],
                "{list}"
            );
        }
    }

    /// `@@id` with `map:` or a sort order is still the primary key; it used
    /// to be left out.
    #[test]
    fn import_keeps_a_named_composite_id() {
        let args = key_attribute(
            "model Tag {\n  a Int\n  b Int\n\n  @@id([a, b(sort: Desc)], map: \"tag_key\")\n}\n",
            "id",
        );
        assert_eq!(
            args,
            [
                (
                    None,
                    AttributeValue::FieldRefList(vec!["a".into(), "b".into()])
                ),
                (
                    Some("map".to_string()),
                    AttributeValue::String("tag_key".to_string())
                ),
            ]
        );
    }

    #[test]
    fn import_routes_env_datasource_url_to_url_env() {
        // `url = env("DATABASE_URL")` used to be stored as the literal string
        // "DATABASE_URL", which the CLI emitter then wrote back out as
        // `url = "DATABASE_URL"` — a bogus connection string.
        let schema = r#"
        datasource db {
            provider = "postgresql"
            url      = env("DATABASE_URL")
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let ds = prax_schema
            .datasource
            .expect("datasource should be present");
        assert_eq!(ds.url_env.as_deref(), Some("DATABASE_URL"));
        assert!(ds.url.is_none());
    }

    #[test]
    fn import_keeps_literal_datasource_url() {
        let schema = r#"
        datasource db {
            provider = "postgresql"
            url      = "postgres://localhost:5432/app"
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let ds = prax_schema
            .datasource
            .expect("datasource should be present");
        assert_eq!(ds.url.as_deref(), Some("postgres://localhost:5432/app"));
        assert!(ds.url_env.is_none());
    }

    #[test]
    fn import_strips_enum_variant_attributes() {
        // `ACTIVE @map("active")` used to become a variant literally named
        // `ACTIVE @map("active")` — invalid Prax output. The name is the
        // first whitespace-delimited token; `@map` becomes the variant's map
        // attribute, and `@@map` attaches to the enum itself.
        let schema = r#"
        enum Status {
            ACTIVE @map("active")
            CLOSED

            @@map("statuses")
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let status = prax_schema.enums.values().next().expect("enum present");

        assert_eq!(status.variants.len(), 2);
        assert_eq!(status.variants[0].name(), "ACTIVE");
        assert_eq!(status.variants[0].db_value(), "active");
        assert_eq!(status.variants[1].name(), "CLOSED");
        assert_eq!(status.variants[1].db_value(), "CLOSED");
        assert_eq!(status.db_name(), "statuses");
    }

    #[test]
    fn import_carries_doc_comments() {
        // `///` comments used to be silently dropped. They attach to the next
        // parsed item (model, field, or enum).
        let schema = r#"
        /// A user of the platform.
        /// Second line of docs.
        model User {
            /// Primary identifier.
            id    Int    @id
            email String
        }

        /// Lifecycle states.
        enum Status {
            ACTIVE
        }
        "#;

        let prax_schema = import_prisma_schema(schema).expect("import should succeed");
        let model = first_model(&prax_schema);
        assert_eq!(
            model.documentation.as_ref().unwrap().text,
            "A user of the platform.\nSecond line of docs."
        );
        assert_eq!(
            model
                .fields
                .get("id")
                .unwrap()
                .documentation
                .as_ref()
                .unwrap()
                .text,
            "Primary identifier."
        );
        assert!(model.fields.get("email").unwrap().documentation.is_none());

        let status = prax_schema.enums.values().next().expect("enum present");
        assert_eq!(
            status.documentation.as_ref().unwrap().text,
            "Lifecycle states."
        );
    }

    /// Prisma's providers are read as prax's; one prax does not have is an
    /// error, not PostgreSQL.
    #[test]
    fn the_datasource_provider_is_kept_or_refused() {
        let import = |provider: &str| {
            import_prisma_schema(&format!(
                "datasource db {{\n  provider = \"{provider}\"\n  url = env(\"DB\")\n}}\n"
            ))
        };
        for (prisma, prax) in [
            ("postgresql", "postgresql"),
            ("cockroachdb", "postgresql"),
            ("mysql", "mysql"),
            ("sqlite", "sqlite"),
            ("sqlserver", "mssql"),
            ("mongodb", "mongodb"),
        ] {
            let provider = import(prisma).unwrap().datasource.unwrap().provider;
            assert_eq!(provider.as_str(), prax, "{prisma}");
        }
        let error = import("oracle").unwrap_err().to_string();
        assert!(
            error.contains("\"oracle\"") && error.contains("\"mssql\""),
            "{error}"
        );
    }
}
