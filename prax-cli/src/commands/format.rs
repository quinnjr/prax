//! `prax format` command - Format Prax schema file(s).
//!
//! Bypasses `prax_schema::load` deliberately: formatting is per-file and
//! syntactic, so cross-file merge/validation would only get in the way.
//!
//! Comments are written back with the item each is about (see
//! `prax_schema::parser::with_comments_of`): the schema has none.

use std::path::Path;

use crate::cli::FormatArgs;
use crate::error::{CliError, CliResult};
use crate::output::{self, success};

/// Run the format command
pub async fn run(args: FormatArgs) -> CliResult<()> {
    output::header("Format Schema");

    let cwd = std::env::current_dir()?;
    let schema_path = match args.schema {
        Some(path) => path,
        None => cwd.join(crate::schema_loader::resolve_schema_path(None)?),
    };

    if !schema_path.exists() {
        return Err(CliError::Config(format!(
            "Schema path not found: {}",
            schema_path.display()
        )));
    }

    output::kv("Schema", &schema_path.display().to_string());
    output::newline();

    let files: Vec<std::path::PathBuf> = if schema_path.is_dir() {
        let discovered = prax_schema::loader::discover(&schema_path).map_err(CliError::from)?;
        if discovered.is_empty() {
            return Err(CliError::Config(format!(
                "No .prax files found under {}",
                schema_path.display()
            )));
        }
        discovered.into_iter().map(|d| d.absolute).collect()
    } else {
        vec![schema_path.clone()]
    };

    let mut any_changed = false;
    let mut any_needs_format = false;
    for file in &files {
        match format_one(file, args.check)? {
            FormatOutcome::Unchanged => {}
            FormatOutcome::Reformatted => any_changed = true,
            FormatOutcome::NeedsFormatting => any_needs_format = true,
        }
    }

    output::newline();
    if args.check {
        if any_needs_format {
            output::error("Some schema files are not formatted correctly.");
            output::info("Run `prax format` to fix formatting.");
            return Err(CliError::Format(
                "One or more schema files need formatting".to_string(),
            ));
        }
        success(&format!(
            "All {} schema file(s) are formatted!",
            files.len()
        ));
    } else if any_changed {
        success(&format!("Formatted {} schema file(s).", files.len()));
    } else {
        success(&format!(
            "All {} schema file(s) are already formatted!",
            files.len()
        ));
    }

    Ok(())
}

enum FormatOutcome {
    Unchanged,
    Reformatted,
    NeedsFormatting,
}

fn format_one(path: &Path, check: bool) -> CliResult<FormatOutcome> {
    let content = std::fs::read_to_string(path)?;
    let formatted =
        format_text(&content).map_err(|e| CliError::Format(format!("{}: {e}", path.display())))?;
    let changed = formatted != content;

    if check {
        return Ok(if changed {
            output::error(&format!("Needs formatting: {}", path.display()));
            FormatOutcome::NeedsFormatting
        } else {
            FormatOutcome::Unchanged
        });
    }

    if changed {
        std::fs::write(path, &formatted)?;
        output::list_item(&format!("Formatted {}", path.display()));
        Ok(FormatOutcome::Reformatted)
    } else {
        Ok(FormatOutcome::Unchanged)
    }
}

/// A schema file's text as the formatter lays it out, comments included.
fn format_text(content: &str) -> CliResult<String> {
    let schema = parse_schema(content)?;
    // Documentation is written back with the other comments.
    let schema = prax_schema::parser::without_documentation(schema);
    prax_schema::parser::with_comments_of(content, &format_schema(&schema))
        .map_err(|e| CliError::Format(e.to_string()))
}

fn parse_schema(content: &str) -> CliResult<prax_schema::Schema> {
    // Formatting is per-file and syntactic: parse only, without
    // validation, so files whose relations resolve only after a
    // multi-file merge still format cleanly. (Validation would also
    // resolve Model->Enum/Composite field types, but the formatter
    // renders FieldType::Model/Enum/Composite identically as the bare
    // name, so the output is unaffected.)
    prax_schema::parse_schema(content).map_err(|e| CliError::Schema(format!("Syntax error: {}", e)))
}

/// Schema text in the formatter's layout, for a command that builds its
/// text by hand: the same schema, within [`MAX_WIDTH`].
///
/// # Errors
///
/// Fails if `text` does not parse.
pub(crate) fn reformat(text: &str) -> CliResult<String> {
    Ok(format_schema(&parse_schema(text)?))
}

/// A model-level attribute from arguments that are already text, for a
/// command that builds its text by hand. Indented one level; one line where
/// that fits, one argument to a line where it does not.
pub(crate) fn model_attribute_line(name: &str, args: &[String]) -> String {
    let pad = " ".repeat(INDENT);
    let one_line = format!("{pad}@@{name}({})", args.join(", "));
    if args.is_empty() || !overflows(0, &one_line) {
        return one_line;
    }
    let mut wrapped = format!("{pad}@@{name}(");
    for arg in args {
        wrapped.push_str(&format!("\n{pad}{pad}{arg},"));
    }
    wrapped.push_str(&format!("\n{pad})"));
    wrapped
}

/// Format a schema AST into a formatted string
fn format_schema(schema: &prax_schema::ast::Schema) -> String {
    let mut output = String::new();
    let mut wrote_section = false;

    // Serialize the datasource declared in the schema, preserving the
    // actual provider/url instead of injecting a hardcoded default.
    if let Some(datasource) = &schema.datasource {
        format_datasource(&mut output, datasource);
        wrote_section = true;
    }

    // Serialize the generator blocks declared in the schema.
    for generator in schema.generators.values() {
        if wrote_section {
            output.push('\n');
        }
        format_generator(&mut output, generator);
        wrote_section = true;
    }

    // Format enums first (since they're used by models)
    for enum_def in schema.enums.values() {
        if wrote_section {
            output.push('\n');
        }
        format_enum(&mut output, enum_def);
        wrote_section = true;
    }

    for sequence in schema.sequences.values() {
        if wrote_section {
            output.push('\n');
        }
        format_sequence(&mut output, sequence);
        wrote_section = true;
    }

    // Format models
    for model in schema.models.values() {
        if wrote_section {
            output.push('\n');
        }
        format_model(&mut output, model);
        wrote_section = true;
    }

    // Format views
    for view in schema.views.values() {
        if wrote_section {
            output.push('\n');
        }
        format_view(&mut output, view);
        wrote_section = true;
    }

    // Format composite types
    for composite in schema.types.values() {
        if wrote_section {
            output.push('\n');
        }
        format_composite(&mut output, composite);
        wrote_section = true;
    }

    for group in schema.server_groups.values() {
        if wrote_section {
            output.push('\n');
        }
        format_server_group(&mut output, group);
        wrote_section = true;
    }

    for policy in &schema.policies {
        if wrote_section {
            output.push('\n');
        }
        format_policy(&mut output, policy);
        wrote_section = true;
    }

    for raw in &schema.raw_sql {
        if wrote_section {
            output.push('\n');
        }
        let name = prax_schema::escape_prax_string(&raw.name);
        output.push_str(&format!("@@sql(\"{name}\", \"\"\"\n{}\n\"\"\")\n", raw.sql));
        wrote_section = true;
    }

    output
}

fn format_datasource(output: &mut String, datasource: &prax_schema::ast::Datasource) {
    output.push_str(&format!("datasource {} {{\n", datasource.name));
    output.push_str(&format!(
        "    provider = \"{}\"\n",
        datasource.provider.as_str()
    ));

    if let Some(url_env) = &datasource.url_env {
        output.push_str(&format!("    url      = env(\"{}\")\n", url_env));
    } else if let Some(url) = &datasource.url {
        output.push_str(&format!("    url      = \"{}\"\n", url));
    }

    if !datasource.extensions.is_empty() {
        let extensions: Vec<String> = datasource
            .extensions
            .iter()
            .map(|ext| {
                let mut args = Vec::new();
                if let Some(schema) = &ext.schema {
                    args.push(format!("schema: \"{}\"", schema));
                }
                if let Some(version) = &ext.version {
                    args.push(format!("version: \"{}\"", version));
                }
                if args.is_empty() {
                    ext.name().to_string()
                } else {
                    format!("{}({})", ext.name(), args.join(", "))
                }
            })
            .collect();
        output.push_str(&format!("    extensions = [{}]\n", extensions.join(", ")));
    }

    for (key, value) in &datasource.properties {
        // env("VAR") values are stored verbatim; re-emit them unquoted
        // so the formatted output stays parseable.
        if value.starts_with("env(") {
            output.push_str(&format!("    {} = {}\n", key, value));
        } else {
            output.push_str(&format!("    {} = \"{}\"\n", key, value));
        }
    }

    output.push_str("}\n");
}

fn format_generator(output: &mut String, generator: &prax_schema::ast::Generator) {
    use prax_schema::ast::{GeneratorToggle, GeneratorValue};

    output.push_str(&format!("generator {} {{\n", generator.name()));

    if let Some(provider) = &generator.provider {
        output.push_str(&format!("    provider = \"{}\"\n", provider));
    }

    if let Some(out) = &generator.output {
        output.push_str(&format!("    output   = \"{}\"\n", out));
    }

    match &generator.generate {
        GeneratorToggle::Always => {}
        GeneratorToggle::Never | GeneratorToggle::Literal(false) => {
            output.push_str("    generate = false\n");
        }
        GeneratorToggle::Literal(true) => {
            output.push_str("    generate = true\n");
        }
        GeneratorToggle::Env(var) => {
            output.push_str(&format!("    generate = env(\"{}\")\n", var));
        }
    }

    for (key, value) in &generator.properties {
        let formatted = match value {
            GeneratorValue::String(s) => format!("\"{}\"", s),
            GeneratorValue::Bool(b) => b.to_string(),
            GeneratorValue::Env(var) => format!("env(\"{}\")", var),
            GeneratorValue::Ident(s) => s.to_string(),
        };
        output.push_str(&format!("    {} = {}\n", key, formatted));
    }

    output.push_str("}\n");
}

/// The longest line the formatter writes, in characters. A field whose
/// attributes do not fit moves them into a `{ ... }` block; an attribute
/// that still does not fit moves its named arguments into a block of their
/// own. Only a single-line string longer than this is left over the limit.
pub(crate) const MAX_WIDTH: usize = 100;

/// One level of indentation.
const INDENT: usize = 4;

/// The width of the widest line of `text` when it starts at column
/// `indent`. Lines after the first carry their own indentation.
fn widest(indent: usize, text: &str) -> usize {
    let mut lines = text.split('\n');
    let first = indent + lines.next().unwrap_or_default().chars().count();
    lines.map(|l| l.chars().count()).fold(first, usize::max)
}

/// Whether `text`, starting at column `indent`, runs past [`MAX_WIDTH`].
fn overflows(indent: usize, text: &str) -> bool {
    widest(indent, text) > MAX_WIDTH
}

/// A field or enum variant: a name, a type (fields only) and attributes.
struct Member<'a> {
    documentation: Option<&'a prax_schema::ast::Documentation>,
    name: &'a str,
    type_str: Option<String>,
    attributes: &'a [prax_schema::ast::Attribute],
}

impl<'a> Member<'a> {
    fn field(field: &'a prax_schema::ast::Field) -> Self {
        Self {
            documentation: field.documentation.as_ref(),
            name: field.name(),
            type_str: Some(format_field_type(&field.field_type, field.modifier)),
            attributes: &field.attributes,
        }
    }

    /// The member on one line, its name and type padded to the given
    /// widths, without indentation.
    fn inline(&self, name_width: usize, type_width: usize) -> String {
        let mut line = match &self.type_str {
            Some(type_str) => format!("{:name_width$} {type_str:type_width$}", self.name),
            None => self.name.to_string(),
        };
        for attr in self.attributes {
            line.push(' ');
            line.push_str(&format_inline_attribute(attr));
        }
        line
    }
}

/// How a member of a body is written.
#[derive(Clone, Copy, PartialEq)]
enum Layout {
    /// On one line, its name and type padded into the body's columns.
    Aligned,
    /// On one line with single spaces: the padding would push it past the
    /// limit, and it fits without.
    Loose,
    /// As a `{ ... }` block of clauses.
    Block,
}

/// Write the members of a body, one to a line where the line fits and as a
/// `{ ... }` block of clauses where it does not.
///
/// A member whose line would hold a line break (a triple-quoted value) is
/// a block too. Names and types are padded across the aligned members
/// only. A block is set off by a blank line on each side.
fn format_members(output: &mut String, members: &[Member<'_>]) {
    let widths = |layout: &[Layout]| {
        let aligned = || {
            members
                .iter()
                .zip(layout)
                .filter(|(_, layout)| **layout == Layout::Aligned)
        };
        let name_width = aligned().map(|(m, _)| m.name.len()).max().unwrap_or(0);
        let type_width = aligned()
            .filter_map(|(m, _)| m.type_str.as_ref().map(String::len))
            .max()
            .unwrap_or(0);
        (name_width, type_width)
    };
    // SQL of several lines (`@sql("""` ... `""")`) is kept as it is, so it
    // does not make its field a block: only the lines around it count.
    let sql_breaks_only = |member: &Member<'_>| {
        let breaks = |a: &&prax_schema::ast::Attribute| format_inline_attribute(a).contains('\n');
        member.attributes.iter().filter(breaks).all(|a| a.is("sql"))
    };
    let too_long = |member: &Member<'_>, line: &str| match line.split_once('\n') {
        None => overflows(INDENT, line.trim_end()),
        Some((first, rest)) => {
            let last = rest.rsplit('\n').next().unwrap_or_default();
            !sql_breaks_only(member) || overflows(INDENT, first) || overflows(0, last)
        }
    };

    // Take the longest overflowing member out of the columns, one at a
    // time: a member can overflow only because of the padding another one
    // sets, and it may fit again once that one is out. It stays on one
    // line if it fits there unpadded, and becomes a block if not.
    let mut layout = vec![Layout::Aligned; members.len()];
    loop {
        let (name_width, type_width) = widths(&layout);
        let longest = members
            .iter()
            .enumerate()
            .filter(|(i, m)| layout[*i] == Layout::Aligned && !m.attributes.is_empty())
            .map(|(i, m)| (i, m.inline(name_width, type_width)))
            .filter(|(i, line)| too_long(&members[*i], line))
            .max_by_key(|(i, line)| (line.chars().count(), usize::MAX - i));
        match longest {
            Some((i, _)) if too_long(&members[i], &members[i].inline(0, 0)) => {
                layout[i] = Layout::Block;
            }
            Some((i, _)) => layout[i] = Layout::Loose,
            None => break,
        }
    }

    let as_block: Vec<bool> = layout.iter().map(|l| *l == Layout::Block).collect();
    let (name_width, type_width) = widths(&layout);
    let pad = " ".repeat(INDENT);
    let mut after_block = false;

    for (i, member) in members.iter().enumerate() {
        if (as_block[i] && i > 0) || after_block {
            output.push('\n');
        }
        after_block = as_block[i];

        if let Some(doc) = member.documentation {
            format_documentation(output, &pad, doc);
        }

        if as_block[i] {
            match &member.type_str {
                Some(type_str) => output.push_str(&format!("{pad}{} {type_str} {{\n", member.name)),
                None => output.push_str(&format!("{pad}{} {{\n", member.name)),
            }
            for attr in member.attributes {
                output.push_str(&format!(
                    "{pad}{pad}{}\n",
                    format_clause(attr, "", 2 * INDENT)
                ));
            }
            output.push_str(&format!("{pad}}}\n"));
        } else {
            let line = match layout[i] {
                Layout::Loose => member.inline(0, 0),
                _ => member.inline(name_width, type_width),
            };
            output.push_str(&format!("{pad}{}\n", line.trim_end()));
        }
    }
}

/// Write the `@@` attributes of a body, after a blank line.
fn format_block_attributes(output: &mut String, attributes: &[prax_schema::ast::Attribute]) {
    if attributes.is_empty() {
        return;
    }
    output.push('\n');
    let pad = " ".repeat(INDENT);
    for attr in attributes {
        output.push_str(&format!("{pad}{}\n", format_clause(attr, "@@", INDENT)));
    }
}

/// Write a documentation comment, one `///` line to a line of its text.
fn format_documentation(output: &mut String, pad: &str, doc: &prax_schema::ast::Documentation) {
    let mut lines: Vec<&str> = doc.text.split('\n').collect();
    if lines.is_empty() {
        lines.push("");
    }
    for line in lines {
        output.push_str(format!("{pad}/// {line}").trim_end());
        output.push('\n');
    }
}

pub(crate) fn format_enum(output: &mut String, enum_def: &prax_schema::ast::Enum) {
    // Documentation
    if let Some(doc) = &enum_def.documentation {
        format_documentation(output, "", doc);
    }

    output.push_str(&format!("enum {} {{\n", enum_def.name()));

    let members: Vec<_> = enum_def
        .variants
        .iter()
        .map(|variant| Member {
            documentation: variant.documentation.as_ref(),
            name: variant.name(),
            type_str: None,
            attributes: &variant.attributes,
        })
        .collect();
    format_members(output, &members);

    // Enum-level attributes, after a blank line, each on a line of its own
    // (the closing brace too).
    format_block_attributes(output, &enum_def.attributes);

    output.push_str("}\n");
}

fn format_server_group(output: &mut String, group: &prax_schema::ast::ServerGroup) {
    if let Some(doc) = &group.documentation {
        format_documentation(output, "", doc);
    }
    output.push_str(&format!("serverGroup {} {{\n", group.name.as_str()));
    for (i, server) in group.servers.values().enumerate() {
        if i > 0 {
            output.push('\n');
        }
        output.push_str(&format!("    server {} {{\n", server.name.as_str()));
        let width = server.properties.keys().map(|name| name.len()).max();
        let width = width.unwrap_or(0);
        for property in server.properties.values() {
            output.push_str(&format!(
                "        {:width$} = {}\n",
                property.name.as_str(),
                property.value
            ));
        }
        output.push_str("    }\n");
    }
    if !group.servers.is_empty() && !group.attributes.is_empty() {
        output.push('\n');
    }
    for attr in &group.attributes {
        let attr = format_clause(attr, "@@", INDENT);
        output.push_str(&format!("    {attr}\n"));
    }
    output.push_str("}\n");
}

/// SQL as a string. Several lines are kept as they are.
fn format_sql(sql: &str) -> String {
    if sql.contains('\n') && !sql.contains("\"\"\"") && sql.trim() == sql {
        format!("\"\"\"\n{sql}\n    \"\"\"")
    } else {
        format!("\"{}\"", prax_schema::escape_prax_string(sql))
    }
}

fn format_policy(output: &mut String, policy: &prax_schema::ast::Policy) {
    use prax_schema::ast::{PolicyCommand, PolicyType};

    // One alone is written without brackets.
    let list = |items: Vec<String>| match items.as_slice() {
        [one] => one.clone(),
        _ => format!("[{}]", items.join(", ")),
    };
    let sql = format_sql;
    if let Some(doc) = &policy.documentation {
        format_documentation(output, "", doc);
    }
    output.push_str(&format!(
        "policy {} on {} {{\n",
        policy.name.as_str(),
        policy.table.as_str()
    ));
    let mut item = |name: &str, value: String| {
        output.push_str(&format!("    {name} {value}\n"));
    };
    if policy.policy_type != PolicyType::Permissive {
        item("as", policy.policy_type.to_string());
    }
    if policy.commands != [PolicyCommand::All] {
        let commands = policy.commands.iter().map(ToString::to_string);
        item("for", list(commands.collect()));
    }
    if !policy.roles.is_empty() {
        item(
            "to",
            list(policy.roles.iter().map(ToString::to_string).collect()),
        );
    }
    if let Some(expr) = &policy.using_expr {
        item("using", sql(expr));
    }
    if let Some(expr) = &policy.check_expr {
        item("check", sql(expr));
    }
    if let Some(schema) = &policy.mssql_schema {
        let schema = prax_schema::escape_prax_string(schema);
        item("mssqlSchema", format!("\"{schema}\""));
    }
    if !policy.mssql_block_operations.is_empty() {
        let operations = policy.mssql_block_operations.iter();
        // Named as the schema does: `AFTER_INSERT`.
        let operations = operations.map(|op| op.as_str().replace(' ', "_"));
        item("mssqlBlock", list(operations.collect()));
    }
    output.push_str("}\n");
}

pub(crate) fn format_sequence(output: &mut String, sequence: &prax_schema::ast::Sequence) {
    if let Some(doc) = &sequence.documentation {
        format_documentation(output, "", doc);
    }
    output.push_str(&format!("sequence {} {{\n", sequence.name()));
    let width = sequence.properties.iter().map(|(n, _)| n.as_str().len());
    let width = width.max().unwrap_or(0);
    for (name, value) in &sequence.properties {
        let value = format_attribute_value(value);
        output.push_str(&format!("    {:width$} = {value}\n", name.as_str()));
    }
    if !sequence.properties.is_empty() && !sequence.attributes.is_empty() {
        output.push('\n');
    }
    for attr in &sequence.attributes {
        let attr = format_clause(attr, "@@", INDENT);
        output.push_str(&format!("    {attr}\n"));
    }
    output.push_str("}\n");
}

pub(crate) fn format_model(output: &mut String, model: &prax_schema::ast::Model) {
    // Documentation
    if let Some(doc) = &model.documentation {
        format_documentation(output, "", doc);
    }

    output.push_str(&format!("model {} {{\n", model.name()));

    let members: Vec<_> = model.fields.values().map(Member::field).collect();
    format_members(output, &members);
    format_block_attributes(output, &model.attributes);

    output.push_str("}\n");
}

pub(crate) fn format_view(output: &mut String, view: &prax_schema::ast::View) {
    // Documentation
    if let Some(doc) = &view.documentation {
        format_documentation(output, "", doc);
    }

    output.push_str(&format!("view {} {{\n", view.name()));

    let members: Vec<_> = view.fields.values().map(Member::field).collect();
    format_members(output, &members);
    format_block_attributes(output, &view.attributes);

    output.push_str("}\n");
}

fn format_composite(output: &mut String, composite: &prax_schema::ast::CompositeType) {
    // Documentation
    if let Some(doc) = &composite.documentation {
        format_documentation(output, "", doc);
    }

    output.push_str(&format!("type {} {{\n", composite.name()));

    let members: Vec<_> = composite.fields.values().map(Member::field).collect();
    format_members(output, &members);

    output.push_str("}\n");
}

fn format_field_type(
    field_type: &prax_schema::ast::FieldType,
    modifier: prax_schema::ast::TypeModifier,
) -> String {
    use prax_schema::ast::{FieldType, ScalarType, TypeModifier};

    let base = match field_type {
        FieldType::Scalar(scalar) => match scalar {
            ScalarType::Int => "Int",
            ScalarType::BigInt => "BigInt",
            ScalarType::Float => "Float",
            ScalarType::String => "String",
            ScalarType::Boolean => "Boolean",
            ScalarType::DateTime => "DateTime",
            ScalarType::Date => "Date",
            ScalarType::Time => "Time",
            ScalarType::Json => "Json",
            ScalarType::Bytes => "Bytes",
            ScalarType::Decimal => "Decimal",
            ScalarType::Uuid => "Uuid",
            ScalarType::Cuid => "Cuid",
            ScalarType::Cuid2 => "Cuid2",
            ScalarType::NanoId => "NanoId",
            ScalarType::Ulid => "Ulid",
            ScalarType::Vector(_) => "Vector",
            ScalarType::HalfVector(_) => "HalfVector",
            ScalarType::SparseVector(_) => "SparseVector",
            ScalarType::Bit(_) => "Bit",
        }
        .to_string(),
        FieldType::Model(name) => name.to_string(),
        FieldType::Enum(name) => name.to_string(),
        FieldType::Composite(name) => name.to_string(),
        FieldType::Unsupported(name) => format!("Unsupported(\"{}\")", name),
    };

    match modifier {
        TypeModifier::Optional => format!("{}?", base),
        TypeModifier::List => format!("{}[]", base),
        TypeModifier::OptionalList => format!("{}[]?", base),
        TypeModifier::Required => base,
    }
}

/// An argument of `attr` as `value` or `name: value`.
fn format_arg(attr: &prax_schema::ast::Attribute, arg: &prax_schema::ast::AttributeArg) -> String {
    match (&arg.name, arg.value.as_string()) {
        (Some(name), _) => format!("{}: {}", name.as_str(), format_attribute_value(&arg.value)),
        // SQL of several lines is kept as it is, in three quotes.
        (None, Some(sql)) if attr.is("sql") => format_sql(sql),
        (None, _) => format_attribute_value(&arg.value),
    }
}

/// A field-level attribute on its field's line: `@name` or `@name(args)`.
fn format_inline_attribute(attr: &prax_schema::ast::Attribute) -> String {
    if attr.args.is_empty() {
        format!("@{}", attr.name())
    } else {
        let args: Vec<String> = attr.args.iter().map(|arg| format_arg(attr, arg)).collect();
        format!("@{}({})", attr.name(), args.join(", "))
    }
}

/// `value` written after `lead` characters on a line indented by `indent`.
/// A list that does not fit there is written one item to a line.
fn format_value_at(value: &prax_schema::ast::AttributeValue, indent: usize, lead: usize) -> String {
    use prax_schema::ast::AttributeValue;

    let flat = format_attribute_value(value);
    if !overflows(indent + lead, &flat) {
        return flat;
    }
    let items: Vec<String> = match value {
        AttributeValue::Array(items) => items.iter().map(format_attribute_value).collect(),
        AttributeValue::FieldRefList(fields) => fields.iter().map(|f| f.to_string()).collect(),
        AttributeValue::IndexKeyList(keys) => keys.iter().map(|k| k.to_string()).collect(),
        AttributeValue::IndexFieldList(fields) => fields.iter().map(|f| f.to_string()).collect(),
        _ => return flat,
    };
    if items.is_empty() {
        return flat;
    }
    let inner = " ".repeat(indent + INDENT);
    let mut wrapped = String::from("[\n");
    for item in items {
        wrapped.push_str(&format!("{inner}{item},\n"));
    }
    wrapped.push_str(&format!("{}]", " ".repeat(indent)));
    wrapped
}

/// An attribute as a clause, starting at column `indent`; lines after the
/// first carry their own indentation.
///
/// `sigil` is `"@@"` for a model-level attribute and empty inside a field
/// or variant block. In order of preference:
///
/// 1. one line: `map "x"`, `db.VarChar(255)`, `@@index([a], type: Hash)`
/// 2. named arguments in a block, one to a line
/// 3. every argument on a line of its own, in parens (a lone list is
///    wrapped itself)
fn format_clause(attr: &prax_schema::ast::Attribute, sigil: &str, indent: usize) -> String {
    use prax_schema::ast::AttributeValue;

    let name = attr.name();
    if attr.args.is_empty() {
        return format!("{sigil}{name}");
    }

    // A model-level attribute keeps its parens, as does a dotted name
    // (`db.VarChar(255)` reads as a type); the rest drop them.
    let flat: Vec<String> = attr.args.iter().map(|arg| format_arg(attr, arg)).collect();
    // So does a bare name (`default(ACTIVE)`): without them it could be
    // read as a second attribute, and the parser refuses it.
    let bare_name = attr
        .args
        .iter()
        .any(|a| a.name.is_none() && matches!(a.value, AttributeValue::Ident(_)));
    let one_line = if !sigil.is_empty() || name.contains('.') || bare_name {
        format!("{sigil}{name}({})", flat.join(", "))
    } else {
        format!("{sigil}{name} {}", flat.join(", "))
    };
    // A lone argument that is not a list cannot be broken up: when it does
    // not fit, no other layout would make it fit either.
    let unbreakable = matches!(
        attr.args.as_slice(),
        [only] if !matches!(
            only.value,
            AttributeValue::Array(_)
                | AttributeValue::FieldRefList(_)
                | AttributeValue::IndexKeyList(_)
                | AttributeValue::IndexFieldList(_)
        )
    );
    if unbreakable || !overflows(indent, &one_line) {
        return one_line;
    }

    let pad = " ".repeat(indent);
    let inner = " ".repeat(indent + INDENT);
    let mut layouts = vec![];

    // Named arguments in a block. Only when every positional argument comes
    // first: the block is read back after the clause line, so anything else
    // would reorder the arguments.
    let positional = attr.args.iter().take_while(|a| a.name.is_none()).count();
    let named = &attr.args[positional..];
    // Nor when a name repeats: inline that parses, in a block it is refused.
    let mut names: Vec<_> = named
        .iter()
        .map(|a| a.name.as_ref().map(|n| n.as_str()))
        .collect();
    names.sort_unstable();
    let repeated = names.windows(2).any(|pair| pair[0] == pair[1]);
    // Nor a value the block reads otherwise than the parentheses do: an
    // index's `fields:`, and an expression that is not a `where:`.
    let is_where =
        |a: &prax_schema::ast::AttributeArg| a.name.as_ref().is_some_and(|n| n.as_str() == "where");
    let block_reads = |a: &prax_schema::ast::AttributeArg| match &a.value {
        AttributeValue::Expr(_) => is_where(a),
        AttributeValue::IndexKeyList(_)
        | AttributeValue::IndexFieldList(_)
        | AttributeValue::SearchVector(_) => false,
        _ => true,
    };
    // Outside parentheses a key is not read as an index's or a check's.
    let special = attr.args[..positional].iter().any(|a| {
        matches!(
            a.value,
            AttributeValue::Expr(_)
                | AttributeValue::IndexKeyList(_)
                | AttributeValue::IndexFieldList(_)
                | AttributeValue::SearchVector(_)
        )
    });
    if !named.is_empty() && !repeated && named.iter().all(|a| a.name.is_some() && block_reads(a)) {
        let mut clause = if positional == 0 {
            format!("{sigil}{name} {{")
        } else if bare_name
            || special
            || flat[0].starts_with(|c: char| c.is_alphabetic() || c == '_')
        {
            // In an enum a bare name after `@@` is the next variant, so
            // arguments that start with one keep their parentheses.
            format!("{sigil}{name}({}) {{", flat[..positional].join(", "))
        } else {
            format!("{sigil}{name} {} {{", flat[..positional].join(", "))
        };
        let key_width = named
            .iter()
            .filter_map(|a| a.name.as_ref())
            .map(|n| n.as_str().len() + 1)
            .max()
            .unwrap_or(0);
        for arg in named {
            let key = arg.name.as_ref().map(|n| format!("{}:", n.as_str()));
            let key = key.unwrap_or_default();
            let value = format_value_at(&arg.value, indent + INDENT, key_width + 1);
            clause.push_str(&format!("\n{inner}{key:key_width$} {value}"));
        }
        clause.push_str(&format!("\n{pad}}}"));
        layouts.push(clause);
    }

    if let [only] = attr.args.as_slice()
        && only.name.is_none()
        && matches!(
            only.value,
            AttributeValue::Array(_)
                | AttributeValue::FieldRefList(_)
                | AttributeValue::IndexKeyList(_)
                | AttributeValue::IndexFieldList(_)
        )
    {
        // A single list: wrap the list itself, `@@unique([` ... `])`.
        let list = format_value_at(&only.value, indent, MAX_WIDTH);
        layouts.push(format!("{sigil}{name}({list})"));
    } else {
        // Every argument on a line of its own.
        let mut clause = format!("{sigil}{name}(");
        for arg in &attr.args {
            let key = arg.name.as_ref().map(|n| format!("{}: ", n.as_str()));
            let key = key.unwrap_or_default();
            let value = format_value_at(&arg.value, indent + INDENT, key.len() + 1);
            clause.push_str(&format!("\n{inner}{key}{value},"));
        }
        clause.push_str(&format!("\n{pad})"));
        layouts.push(clause);
    }

    // The first layout that fits. When none does (a string too long for any
    // line), the first whose opening line fits: it still leaves that string
    // on a line of its own.
    let opening_fits = |layout: &String| {
        let opening = layout.split('\n').next().unwrap_or_default();
        !overflows(indent, opening)
    };
    let choice = layouts
        .iter()
        .position(|layout| !overflows(indent, layout))
        .or_else(|| layouts.iter().position(opening_fits))
        .unwrap_or(layouts.len() - 1);
    layouts.swap_remove(choice)
}

fn format_attribute_value(value: &prax_schema::ast::AttributeValue) -> String {
    use prax_schema::ast::AttributeValue;

    match value {
        // Escaped as the grammar reads it back (`\"`, `\\`), so a value
        // with a quote or a backslash survives a write and parse.
        // A string with a line break is written triple-quoted, which keeps
        // it byte for byte. That form has no escapes, so a string it cannot
        // hold falls through to the quoted one.
        AttributeValue::String(s)
            if s.contains('\n') && !s.contains("\"\"\"") && !s.ends_with('"') =>
        {
            format!("\"\"\"{s}\"\"\"")
        }
        AttributeValue::String(s) => format!("\"{}\"", prax_schema::escape_prax_string(s)),
        AttributeValue::Int(i) => i.to_string(),
        // A whole float keeps its point (`1.0`), or it would read back as
        // an integer.
        AttributeValue::Float(f) if f.is_finite() && f.fract() == 0.0 => format!("{f:.1}"),
        AttributeValue::Float(f) => f.to_string(),
        AttributeValue::Boolean(b) => b.to_string(),
        AttributeValue::Ident(id) => id.to_string(),
        AttributeValue::Function(name, args) => {
            if args.is_empty() {
                format!("{}()", name)
            } else {
                let arg_strs: Vec<String> = args.iter().map(format_attribute_value).collect();
                format!("{}({})", name, arg_strs.join(", "))
            }
        }
        AttributeValue::Array(items) => {
            let item_strs: Vec<String> = items.iter().map(format_attribute_value).collect();
            format!("[{}]", item_strs.join(", "))
        }
        AttributeValue::FieldRef(field) => field.to_string(),
        AttributeValue::Expr(expr) => expr.to_string(),
        AttributeValue::SearchVector(vector) => vector.to_string(),
        AttributeValue::IndexKeyList(keys) => {
            let keys: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
            format!("[{}]", keys.join(", "))
        }
        AttributeValue::IndexFieldList(fields) => {
            let columns: Vec<String> = fields.iter().map(|f| f.to_string()).collect();
            format!("[{}]", columns.join(", "))
        }
        AttributeValue::FieldRefList(fields) => {
            format!(
                "[{}]",
                fields
                    .iter()
                    .map(|f| f.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(src: &str) -> String {
        let schema = parse_schema(src).unwrap_or_else(|e| panic!("{e:?}\n{src}"));
        format_schema(&schema)
    }

    /// What the formatter writes of a schema, as JSON without source spans.
    fn shape(src: &str) -> serde_json::Value {
        fn strip(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    map.remove("span");
                    map.values_mut().for_each(strip);
                }
                serde_json::Value::Array(items) => items.iter_mut().for_each(strip),
                _ => {}
            }
        }
        let schema = parse_schema(src).unwrap_or_else(|e| panic!("{e:?}\n{src}"));
        let mut value = serde_json::json!({
            "enums": schema.enums,
            "models": schema.models,
            "views": schema.views,
            "types": schema.types,
            "server_groups": schema.server_groups,
            "policies": schema.policies,
            "raw_sql": schema.raw_sql,
        });
        strip(&mut value);
        value
    }

    /// Formatting keeps the schema, and formatting twice changes nothing.
    fn assert_stable(src: &str) -> String {
        let out = format(src);
        assert_eq!(shape(src), shape(&out), "the schema changed:\n{out}");
        assert_eq!(format(&out), out, "formatting is not idempotent:\n{out}");
        for line in out.lines() {
            assert_eq!(line, line.trim_end(), "trailing whitespace in:\n{out}");
        }
        out
    }

    fn assert_within_width(out: &str) {
        for line in out.lines() {
            assert!(
                line.chars().count() <= MAX_WIDTH,
                "{} columns: {line}\n{out}",
                line.chars().count()
            );
        }
    }

    #[test]
    fn test_short_schema_is_unchanged() {
        let src = r#"enum Role {
    Admin
    Member @map("member")

    @@map("user_role")
}

model User {
    id        Int      @id @auto
    email     String   @unique @db.VarChar(255)
    name      String?
    createdAt DateTime @default(now())
    posts     Post[]

    @@index([email, createdAt], name: "user_email_created")
    @@map("users")
}

view Totals {
    total Int
    month Date @map("m")

    @@unique([month])
}

type Address {
    street String @map("street_line")
    city   String
}
"#;
        assert_eq!(assert_stable(src), src);
    }

    #[test]
    fn test_field_stays_inline_at_the_limit_and_becomes_a_block_past_it() {
        // `    f Int @map("` is 16 columns and `")` two more.
        let at_limit = "x".repeat(MAX_WIDTH - 18);
        let out = assert_stable(&format!("model M {{\n f Int @map(\"{at_limit}\")\n}}"));
        let line = format!("    f Int @map(\"{at_limit}\")");
        assert_eq!(line.chars().count(), MAX_WIDTH);
        assert_eq!(out, format!("model M {{\n{line}\n}}\n"));

        let past_limit = "x".repeat(MAX_WIDTH - 17);
        let out = assert_stable(&format!("model M {{\n f Int @map(\"{past_limit}\")\n}}"));
        assert_eq!(
            out,
            format!("model M {{\n    f Int {{\n        map \"{past_limit}\"\n    }}\n}}\n")
        );
        assert_within_width(&out);
    }

    #[test]
    fn test_long_field_becomes_a_block_of_clauses() {
        let out = assert_stable(
            r#"
model Post {
    id Int @id @auto
    slug String @unique @map("url_slug") @db.VarChar(255) @validate.slug @default("a-default-value-for-this-slug")
    title String
    author User @relation(fields: [authorId], references: [id], onDelete: Cascade, onUpdate: Restrict, deferrable: Deferred)
    manager User? @relation("PostManager", fields: [managerId], references: [id], onDelete: SetNull, onUpdate: Cascade)
    authorId Int
}
"#,
        );
        assert_eq!(
            out,
            r#"model Post {
    id       Int    @id @auto

    slug String {
        unique
        map "url_slug"
        db.VarChar(255)
        validate.slug
        default "a-default-value-for-this-slug"
    }

    title    String

    author User {
        relation {
            fields:     [authorId]
            references: [id]
            onDelete:   Cascade
            onUpdate:   Restrict
            deferrable: Deferred
        }
    }

    manager User? {
        relation "PostManager" {
            fields:     [managerId]
            references: [id]
            onDelete:   SetNull
            onUpdate:   Cascade
        }
    }

    authorId Int
}
"#
        );
        assert_within_width(&out);
    }

    #[test]
    fn test_block_fields_do_not_set_the_padding_of_inline_ones() {
        // `b` fits on its line only once the long-named field, which
        // would set the padding, is a block.
        let filler = "y".repeat(70);
        let src = format!(
            "model M {{\n a_field_with_a_rather_long_name Int @map(\"{filler}\") @unique\n b Int @map(\"{filler}\")\n}}"
        );
        let out = assert_stable(&src);
        assert!(
            out.contains(&format!("\n    b Int @map(\"{filler}\")\n")),
            "{out}"
        );
        assert!(
            out.contains("\n    a_field_with_a_rather_long_name Int {\n"),
            "{out}"
        );
        assert_within_width(&out);
    }

    #[test]
    fn test_first_and_last_block_fields_have_no_blank_line_at_the_braces() {
        let filler = "y".repeat(90);
        let out = assert_stable(&format!(
            "model M {{\n a Int @map(\"{filler}\")\n b Int\n c Int @map(\"{filler}\")\n d Int @map(\"{filler}\")\n}}"
        ));
        assert_eq!(
            out,
            format!(
                "model M {{\n    a Int {{\n        map \"{filler}\"\n    }}\n\n    b Int\n\n    c Int {{\n        map \"{filler}\"\n    }}\n\n    d Int {{\n        map \"{filler}\"\n    }}\n}}\n"
            )
        );
    }

    #[test]
    fn test_model_attributes_keep_their_spelling_until_they_overflow() {
        let out = assert_stable(
            r#"
model Document {
    id Int @id

    @@index [title]
    @@index([embedding], type: Hnsw, ops: Cosine, m: 32, ef_construction: 128, name: "doc_embedding_cosine_idx")
    @@unique([tenantIdentifier, organizationIdentifier, externalReferenceNumber, anotherColumnName, oneMore])
    @@index(type: Gin, [firstRatherLongColumnName, secondRatherLongColumnName, thirdRatherLongColumnName], ops: jsonb_path_ops)
}
"#,
        );
        assert_eq!(
            out,
            r#"model Document {
    id Int @id

    @@index([title])
    @@index [embedding] {
        type:            Hnsw
        ops:             Cosine
        m:               32
        ef_construction: 128
        name:            "doc_embedding_cosine_idx"
    }
    @@unique([
        tenantIdentifier,
        organizationIdentifier,
        externalReferenceNumber,
        anotherColumnName,
        oneMore,
    ])
    @@index(
        type: Gin,
        [firstRatherLongColumnName, secondRatherLongColumnName, thirdRatherLongColumnName],
        ops: jsonb_path_ops,
    )
}
"#
        );
        assert_within_width(&out);
    }

    #[test]
    fn test_long_list_in_a_named_block_wraps() {
        let columns: Vec<String> = (0..8)
            .map(|i| format!("aRatherLongColumnName{i}"))
            .collect();
        let src = format!(
            "model M {{\n a Int\n\n @@index([a], include: [{}], name: \"idx\")\n}}",
            columns.join(", ")
        );
        let out = assert_stable(&src);
        assert!(
            out.contains(
                "    @@index [a] {\n        include: [\n            aRatherLongColumnName0,\n"
            ),
            "{out}"
        );
        assert!(
            out.contains(
                "            aRatherLongColumnName7,\n        ]\n        name:    \"idx\"\n    }\n"
            ),
            "{out}"
        );
        assert_within_width(&out);
    }

    #[test]
    fn test_value_with_a_line_break_makes_a_block_and_is_kept_verbatim() {
        let src = "model M {\n total Int @generated(\"\"\"\n  (a * b)\n    - c\n\"\"\") @stored\n id Int @id\n}";
        let out = assert_stable(src);
        assert_eq!(
            out,
            "model M {\n    total Int {\n        generated \"\"\"\n  (a * b)\n    - c\n\"\"\"\n        stored\n    }\n\n    id Int @id\n}\n"
        );
    }

    #[test]
    fn test_string_the_triple_quoted_form_cannot_hold_stays_quoted() {
        // A line break inside ordinary quotes parses, so these round-trip
        // through the escaped form.
        for value in ["a\nb\"\"\"c", "a\nb\"", "a\n\\\"b\""] {
            let src = format!(
                "model M {{\n f Int @map(\"{}\")\n}}",
                prax_schema::escape_prax_string(value)
            );
            let out = assert_stable(&src);
            assert!(!out.contains("map \"\"\""), "{out}");
        }
    }

    #[test]
    fn test_string_too_long_for_any_line_keeps_the_simplest_layout() {
        let long = "z".repeat(120);
        let out = assert_stable(&format!(
            "model M {{\n f Int @map(\"{long}\")\n\n @@map(\"{long}\")\n}}"
        ));
        assert_eq!(
            out,
            format!(
                "model M {{\n    f Int {{\n        map \"{long}\"\n    }}\n\n    @@map(\"{long}\")\n}}\n"
            )
        );
    }

    #[test]
    fn test_enum_variant_view_field_and_type_field_blocks() {
        let long = "v".repeat(90);
        let out = assert_stable(&format!(
            "enum E {{\n A\n B @map(\"{long}\")\n C\n}}\n\nview V {{\n a Int @map(\"{long}\")\n}}\n\ntype T {{\n a Int @map(\"{long}\")\n}}"
        ));
        assert_eq!(
            out,
            format!(
                "enum E {{\n    A\n\n    B {{\n        map \"{long}\"\n    }}\n\n    C\n}}\n\nview V {{\n    a Int {{\n        map \"{long}\"\n    }}\n}}\n\ntype T {{\n    a Int {{\n        map \"{long}\"\n    }}\n}}\n"
            )
        );
    }

    #[test]
    fn test_dotted_attribute_keeps_parens_in_a_block() {
        let long = "w".repeat(90);
        let out = assert_stable(&format!(
            "model M {{\n f Decimal @db.Decimal(18, 4) @validate.range(0, 10) @map(\"{long}\")\n}}"
        ));
        assert!(
            out.contains("        db.Decimal(18, 4)\n        validate.range(0, 10)\n"),
            "{out}"
        );
    }

    #[test]
    fn test_repository_schemas_survive_formatting() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let files = [
            "examples/schema.prax",
            "examples/prax/schema.prax",
            "prax/schema.prax",
            "prax-codegen/tests/fixtures/schema.prax",
            "prax-cli/tests/docs_index_examples.prax",
            "tests/fixtures/basic.prax",
            "tests/fixtures/relations.prax",
            "tests/fixtures/scalar_lists.prax",
        ];
        for file in files {
            let src =
                std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
            let out = assert_stable(&src);
            assert_within_width(&out);
        }
    }

    #[test]
    fn test_policies_raw_sql_and_server_groups_are_kept() {
        let src = r#"model Doc {
    id Int @id
}

serverGroup Cluster {
    server primary {
        url    = env("PRIMARY_URL")
        role   = "primary"
        weight = 2
    }

    server replica {
        url      = "postgres://replica/db"
        readOnly = true
    }

    @@strategy(ReadReplica)
}

/// Tenants see their own rows.
policy TenantIsolation on Doc {
    as RESTRICTIVE
    for [SELECT, UPDATE]
    to [authenticated, admin]
    using """
tenant_id = current_setting('app.tenant')::int
        AND deleted_at IS NULL
    """
    check "tenant_id = current_setting('app.tenant')::int"
    mssqlSchema "Security"
    mssqlBlock [AFTER_INSERT, BEFORE_DELETE]
}

policy Open on Doc {
    for SELECT
    to authenticated
    using "true"
    mssqlBlock AFTER_UPDATE
}

policy Defaults on Doc {
}

@@sql("doc_stats", """
CREATE VIEW doc_stats AS
    SELECT count(*) AS n FROM docs
""")
"#;
        assert_eq!(assert_stable(src), src);

        // However it was laid out, nothing is dropped.
        let loose = r#"
@@sql("v", """   SELECT 1   """)
policy P on Doc { for ALL
  as PERMISSIVE
  using """ a = 1 """ }
serverGroup G {
  @@strategy(ReadReplica)
}
model Doc {
  id Int @id
}
"#;
        assert_eq!(
            assert_stable(loose),
            "model Doc {\n    id Int @id\n}\n\nserverGroup G {\n    @@strategy(ReadReplica)\n}\n\npolicy P on Doc {\n    using \"a = 1\"\n}\n\n@@sql(\"v\", \"\"\"\nSELECT 1\n\"\"\")\n"
        );
    }

    #[test]
    fn test_checks_and_expression_indexes_are_laid_out_within_the_width() {
        let name = "n".repeat(40);
        let src = format!(
            r#"model Issue {{
    id       Int       @id
    tenantId Int
    email    String
    state    String
    mergedAt DateTime?
    closedAt DateTime?

    @@check(iff(state = "merged", mergedAt is not null) and not_both(mergedAt, closedAt), map: "{name}")
    @@unique([tenantId, lower(email), coalesce(mergedAt, closedAt)], where: state in ["draft", "open"], map: "{name}")
    @@index([tenantId, mergedAt(sort: Desc, nulls: Last), closedAt(sort: Desc)], type: BTree, map: "{name}")
    @@index([tenantId], where: "state <> 'closed' AND merged_at IS NOT NULL", map: "{name}_partial")
}}
"#
        );
        let out = assert_stable(&src);
        assert_within_width(&out);
        // The keys stay in parentheses, where they are read as an index's.
        assert!(out.contains("@@unique([tenantId, lower(email)"), "{out}");
        assert!(out.contains("    @@check(iff("), "{out}");
    }

    #[test]
    fn test_comments_stay_with_fields_that_become_blocks() {
        let name = "c".repeat(70);
        let src = format!(
            "model A {{\n  // the key\n  id Int @id // primary\n  /// Its slug.\n  \
             slug String @unique @map(\"{name}\") @default(\"none\") // trailing\n  \
             // last\n}}\n"
        );
        let out = format_text(&src).unwrap();
        assert_within_width(&out);
        for comment in [
            "// the key",
            "// primary",
            "/// Its slug.",
            "// trailing",
            "// last",
        ] {
            assert_eq!(out.matches(comment).count(), 1, "{comment}:\n{out}");
        }
        assert!(
            out.contains("    /// Its slug.\n    slug String {\n"),
            "{out}"
        );
        assert_eq!(format_text(&out).unwrap(), out);
        // A comment inside a block goes above its field.
        let block = "model A {\n    id Int {\n        id // the key\n        auto\n    }\n}\n";
        let out = format_text(block).unwrap();
        assert_eq!(out, "model A {\n    // the key\n    id Int @id @auto\n}\n");
    }

    #[test]
    fn test_sql_of_several_lines_stays_on_its_field() {
        let src =
            "model A {\n    id   Int    @id\n    body String @sql(\"\"\"\na\n  b\n    \"\"\")\n}\n";
        assert_eq!(assert_stable(src), src);
    }

    #[test]
    fn test_documentation_keeps_its_indentation_and_blank_lines() {
        let src = r#"/// Example:
///
///     let x = 1;
///   - nested
model A {
    ///
    id Int @id
}
"#;
        assert_eq!(assert_stable(src), src);
    }

    #[test]
    fn test_repeated_named_argument_is_not_moved_into_a_block() {
        let long = "n".repeat(50);
        let src = format!(
            "model A {{\n    id Int @id\n\n    @@index([id], name: \"{long}\", name: \"{long}\")\n}}\n"
        );
        let out = assert_stable(&src);
        assert!(out.contains("@@index(\n"), "{out}");
        assert_within_width(&out);
    }

    #[test]
    fn test_enum_attribute_with_a_leading_name_keeps_its_parentheses() {
        let reason = "r".repeat(70);
        for first in ["Strict", "true", "now()"] {
            let src = format!(
                "enum Role {{\n    Admin\n    User\n\n    @@audit({first}, owner: \"team\", reason: \"{reason}\")\n}}\n"
            );
            let out = assert_stable(&src);
            assert!(out.contains(&format!("@@audit({first}) {{\n")), "{out}");
            assert_within_width(&out);
        }
    }

    #[test]
    fn test_untrimmed_policy_expression_stays_quoted() {
        let src = "model A {\n    id Int @id\n}\n\npolicy P on A {\n    using \"  a = 1\n and b = 2\"\n}\n";
        let out = assert_stable(src);
        assert!(out.contains("using \"  a = 1\n and b = 2\""), "{out}");
    }

    #[test]
    fn test_field_pushed_over_by_padding_stays_on_one_line() {
        let src = r#"model Place {
    id Int @id @default(autoincrement()) @map("place_identifier") @db.Integer
    shortDescriptionForListingPages String?
    boundary Unsupported("geometry(MultiPolygon, 4326)")
    name String @unique
}
"#;
        let expected = r#"model Place {
    id Int @id @default(autoincrement()) @map("place_identifier") @db.Integer
    shortDescriptionForListingPages String?
    boundary                        Unsupported("geometry(MultiPolygon, 4326)")
    name                            String                                      @unique
}
"#;
        assert_eq!(assert_stable(src), expected);
        assert_within_width(expected);
    }

    #[test]
    fn test_documentation_is_kept() {
        let long = "d".repeat(90);
        let src = format!(
            r#"/// An enum.
enum E {{
    /// First.
    X
    Y
}}

/// A model,
/// on two lines.
model A {{
    /// The key.
    id Int @id

    /// A long one.
    f Int {{
        map "{long}"
    }}
}}

/// A view.
view V {{
    /// Total.
    total Int
}}

/// A type.
type T {{
    /// Street.
    street String
}}
"#
        );
        assert_eq!(assert_stable(&src), src);
    }

    #[test]
    fn test_model_attribute_line_wraps_past_the_limit() {
        let short = vec![
            "source: Conditions".to_string(),
            "materializedOnly: false".to_string(),
        ];
        assert_eq!(
            model_attribute_line("timescale.continuous", &short),
            "    @@timescale.continuous(source: Conditions, materializedOnly: false)"
        );
        assert_eq!(model_attribute_line("ignore", &[]), "    @@ignore()");

        let long = vec![
            "source: ConditionsMeasuredAtEveryWeatherStation".to_string(),
            "scheduleInterval: \"1 hour\"".to_string(),
            "startOffset: \"3 hours\"".to_string(),
            "endOffset: \"1 hour\"".to_string(),
            "materializedOnly: false".to_string(),
        ];
        let wrapped = model_attribute_line("timescale.continuous", &long);
        assert_eq!(
            wrapped,
            "    @@timescale.continuous(\n        source: ConditionsMeasuredAtEveryWeatherStation,\n        scheduleInterval: \"1 hour\",\n        startOffset: \"3 hours\",\n        endOffset: \"1 hour\",\n        materializedOnly: false,\n    )"
        );
        assert_within_width(&wrapped);

        // Both spellings read back as the same attribute.
        let model = |attr: &str| format!("view V {{\n    a Int\n{attr}\n}}");
        let flat = format!("    @@timescale.continuous({})", long.join(", "));
        assert_eq!(shape(&model(&wrapped)), shape(&model(&flat)));
    }

    #[test]
    fn test_reformat_lays_out_text_built_by_hand() {
        let long = "q".repeat(90);
        let text = format!("model M {{\n  id Int @id\n  f String @map(\"{long}\") @unique\n}}\n");
        let out = reformat(&text).unwrap();
        assert_eq!(
            out,
            format!(
                "model M {{\n    id Int @id\n\n    f String {{\n        map \"{long}\"\n        unique\n    }}\n}}\n"
            )
        );
        assert!(reformat("model M {").is_err());
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn value() -> impl Strategy<Value = String> {
            prop_oneof![
                "[a-z][a-zA-Z0-9_]{0,10}".prop_map(|s| s),
                (-1000i64..1000).prop_map(|n| n.to_string()),
                "[ a-zA-Z0-9_=<>()']{0,24}".prop_map(|s| format!("\"{s}\"")),
                "[a-z][a-zA-Z0-9]{0,5}\n[ a-z()*+-]{0,20}x\n"
                    .prop_map(|s| format!("\"\"\"{s}\"\"\"")),
                prop::collection::vec("[a-z][a-zA-Z0-9]{0,14}", 1..9)
                    .prop_map(|items| format!("[{}]", items.join(", "))),
                "[a-z][a-zA-Z]{0,5}".prop_map(|s| format!("{s}()")),
            ]
        }

        fn attribute() -> impl Strategy<Value = String> {
            (
                "[a-z][a-zA-Z]{0,8}(\\.[A-Z][a-zA-Z]{0,6})?",
                prop::collection::vec(value(), 0..3),
                prop::collection::btree_map("[a-z][a-zA-Z]{0,9}", value(), 0..6),
                any::<bool>(),
            )
                .prop_map(|(name, positional, named, named_first)| {
                    let named: Vec<String> = named
                        .into_iter()
                        .map(|(k, v)| format!("{k}: {v}"))
                        .collect();
                    let args: Vec<String> = if named_first {
                        named.into_iter().chain(positional).collect()
                    } else {
                        positional.into_iter().chain(named).collect()
                    };
                    if args.is_empty() {
                        name
                    } else {
                        format!("{name}({})", args.join(", "))
                    }
                })
        }

        fn member() -> impl Strategy<Value = (String, Vec<String>)> {
            (
                "[A-Z][a-zA-Z]{0,7}(\\?|\\[\\])?",
                prop::collection::vec(attribute(), 0..6),
            )
        }

        proptest! {
            /// Whatever the attributes, formatting keeps the schema, is
            /// idempotent, and writes no line past the limit: every value
            /// generated here is short enough to fit on a line of its own.
            #[test]
            fn formatted_schema_is_the_same_schema_within_the_width(
                fields in prop::collection::vec(member(), 1..6),
                variants in prop::collection::vec(prop::collection::vec(attribute(), 0..4), 1..4),
                model_attrs in prop::collection::vec(attribute(), 0..4),
            ) {
                let mut src = String::from("enum E {\n");
                for (i, attrs) in variants.iter().enumerate() {
                    src.push_str(&format!(" V{i}"));
                    for attr in attrs {
                        src.push_str(&format!(" @{attr}"));
                    }
                    src.push('\n');
                }
                src.push_str("}\n\nmodel M {\n");
                for (i, (type_str, attrs)) in fields.iter().enumerate() {
                    src.push_str(&format!(" field{i} {type_str}"));
                    for attr in attrs {
                        src.push_str(&format!(" @{attr}"));
                    }
                    src.push('\n');
                }
                for attr in &model_attrs {
                    src.push_str(&format!(" @@{attr}\n"));
                }
                src.push_str("}\n");

                let out = assert_stable(&src);
                assert_within_width(&out);
            }
        }
    }
}
