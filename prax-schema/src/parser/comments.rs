//! The comments of a schema file: which the grammar skips.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use pest::Parser;
use pest::iterators::Pair;

use super::{PraxParser, Rule, syntax_error};
use crate::ast::{Documentation, Schema, Span};
use crate::error::{SchemaError, SchemaResult};

/// `source` with each line ended by a line feed, also one ended by only a
/// carriage return. Everything stays where it was.
fn unix_lines(source: &str) -> String {
    let is_alone = |at: usize| !source[at + 1..].starts_with('\n');
    let unix = source.char_indices().map(|(at, c)| match c {
        '\r' if is_alone(at) => '\n',
        c => c,
    });
    unix.collect()
}

/// Where each comment of `source` is (`//` to the end of its line), but
/// what only looks like one in a string.
fn comments(source: &str) -> Vec<Range<usize>> {
    let bytes = source.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let rest = &source.as_bytes()[at..];
        if rest.starts_with(b"\"\"\"") {
            let end = source[at + 3..].find("\"\"\"");
            at = end.map_or(bytes.len(), |end| at + 3 + end + 3);
        } else if rest[0] == b'"' {
            at += 1;
            while at < bytes.len() && bytes[at] != b'"' {
                let is_escape =
                    bytes[at] == b'\\' && matches!(bytes.get(at + 1), Some(b'"' | b'\\'));
                at += if is_escape { 2 } else { 1 };
            }
            at += 1;
        } else if rest.starts_with(b"//") {
            let end = source[at..].find('\n').map_or(source.len(), |n| at + n);
            let text = source[at..end].trim_end();
            found.push(at..at + text.len());
            at = end;
        } else {
            at += 1;
        }
    }
    found
}

/// Give each item of `schema`, parsed from `source`, the `///` lines right
/// above it.
pub(super) fn document(schema: &mut Schema, source: &str) {
    if !source.contains("///") {
        return;
    }
    let source = unix_lines(source);
    let source = source.as_str();
    let mut documents: HashMap<usize, Range<usize>> = HashMap::new();
    for comment in comments(source) {
        let start = source[..comment.start].rfind('\n').map_or(0, |n| n + 1);
        // Four slashes are a plain comment (a `/////` banner), as in Rust.
        let text = &source[comment.clone()];
        let is_document = text.starts_with("///") && !text.starts_with("////");
        if is_document && source[start..comment.start].trim().is_empty() {
            documents.insert(start, comment);
        }
    }
    let above = |span: Span| -> Option<Documentation> {
        let mut start = source[..span.start].rfind('\n').map_or(0, |n| n + 1);
        if !source[start..span.start].trim().is_empty() {
            return None;
        }
        let mut lines: Vec<&Range<usize>> = Vec::new();
        while start > 0 {
            start = source[..start - 1].rfind('\n').map_or(0, |n| n + 1);
            let Some(comment) = documents.get(&start) else {
                break;
            };
            lines.push(comment);
        }
        lines.reverse();
        let span = Span::new(lines.first()?.start, lines.last()?.end);
        let text: Vec<&str> = lines
            .iter()
            .map(|line| {
                // Past the `///` and one space, the line is kept as written:
                // indentation is how a doc marks a code block or a nested list.
                let text = &source[(*line).clone()][3..];
                text.strip_prefix(' ').unwrap_or(text).trim_end()
            })
            .collect();
        Some(Documentation::new(text.join("\n"), span))
    };
    for model in schema.models.values_mut() {
        model.documentation = above(model.span);
        for field in model.fields.values_mut() {
            field.documentation = above(field.span);
        }
    }
    for enum_def in schema.enums.values_mut() {
        enum_def.documentation = above(enum_def.span);
        for variant in &mut enum_def.variants {
            variant.documentation = above(variant.span);
        }
    }
    for type_def in schema.types.values_mut() {
        type_def.documentation = above(type_def.span);
        for field in type_def.fields.values_mut() {
            field.documentation = above(field.span);
        }
    }
    for view in schema.views.values_mut() {
        view.documentation = above(view.span);
        for field in view.fields.values_mut() {
            field.documentation = above(field.span);
        }
    }
    for sequence in schema.sequences.values_mut() {
        sequence.documentation = above(sequence.span);
    }
    for group in schema.server_groups.values_mut() {
        group.documentation = above(group.span);
    }
    for policy in &mut schema.policies {
        policy.documentation = above(policy.span);
    }
}

/// `schema` without the documentation of its items.
pub fn without_documentation(mut schema: Schema) -> Schema {
    let fields = schema
        .models
        .values_mut()
        .flat_map(|m| m.fields.values_mut())
        .chain(
            schema
                .types
                .values_mut()
                .flat_map(|t| t.fields.values_mut()),
        )
        .chain(
            schema
                .views
                .values_mut()
                .flat_map(|v| v.fields.values_mut()),
        );
    fields.for_each(|f| f.documentation = None);
    schema
        .models
        .values_mut()
        .for_each(|m| m.documentation = None);
    schema
        .types
        .values_mut()
        .for_each(|t| t.documentation = None);
    schema
        .views
        .values_mut()
        .for_each(|v| v.documentation = None);
    for enum_def in schema.enums.values_mut() {
        enum_def.documentation = None;
        let variants = enum_def.variants.iter_mut();
        variants.for_each(|v| v.documentation = None);
    }
    let sequences = schema.sequences.values_mut();
    sequences.for_each(|s| s.documentation = None);
    let groups = schema.server_groups.values_mut();
    groups.for_each(|g| g.documentation = None);
    schema
        .policies
        .iter_mut()
        .for_each(|p| p.documentation = None);
    schema
}

/// An item of a schema file, or the end of a block.
struct Item {
    /// The same in a file that says the same.
    key: String,
    span: Range<usize>,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A block (`model User { ... }`).
    Block,
    /// One without items of its own (a field, an attribute).
    Leaf,
    /// The closing brace of a block.
    Close,
}

/// The items of `source`, in order.
fn items(source: &str) -> SchemaResult<Vec<Item>> {
    let mut pairs =
        PraxParser::parse(Rule::schema, source).map_err(|e| syntax_error(source, &e))?;
    let mut found = Vec::new();
    if let Some(schema) = pairs.next() {
        collect(schema, "", &mut found);
    }
    // The grammar counts a comment after an item as its end.
    for comment in comments(source).iter().rev() {
        for item in &mut found {
            if item.span.end == comment.end && item.span.start < comment.start {
                let text = source[item.span.start..comment.start].trim_end();
                item.span.end = item.span.start + text.len();
            }
        }
    }
    found.sort_by_key(|item| item.span.start);
    Ok(found)
}

fn collect(parent: Pair<'_, Rule>, prefix: &str, found: &mut Vec<Item>) {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for pair in parent.into_inner() {
        // `model_body_item` and the like only wrap one.
        let pair = match pair.as_rule() {
            Rule::model_body_item
            | Rule::enum_body_item
            | Rule::sequence_item
            | Rule::server_group_item
            | Rule::policy_item => match pair.into_inner().next() {
                Some(inner) => inner,
                None => continue,
            },
            _ => pair,
        };
        let is_block = match pair.as_rule() {
            Rule::datasource_def
            | Rule::generator_def
            | Rule::model_def
            | Rule::enum_def
            | Rule::type_def
            | Rule::view_def
            | Rule::sequence_def
            | Rule::server_group_def
            | Rule::server_def
            | Rule::policy_def => true,
            Rule::NEWLINE | Rule::EOI | Rule::identifier => continue,
            _ => false,
        };
        let name = pair.clone().into_inner().next();
        let name = name
            .filter(|n| matches!(n.as_rule(), Rule::identifier | Rule::attribute_name))
            .map(|n| n.as_str().to_string())
            .unwrap_or_default();
        let key = format!("{prefix}/{:?} {name}", pair.as_rule());
        let nth = seen.entry(key.clone()).or_default();
        let key = format!("{key} {nth}");
        *nth += 1;
        let text = pair.as_str().trim_end();
        let span = pair.as_span().start()..pair.as_span().start() + text.len();
        if is_block {
            found.push(Item {
                key: format!("{key} }}"),
                span: span.end - 1..span.end,
                kind: Kind::Close,
            });
            collect(pair, &key, found);
        }
        found.push(Item {
            key,
            span,
            kind: if is_block { Kind::Block } else { Kind::Leaf },
        });
    }
}

/// The comments that go above, and after, one line.
#[derive(Default)]
struct Beside<'a> {
    /// Each with whether a blank line is before and after it.
    above: Vec<(&'a str, bool, bool)>,
    after: Option<&'a str>,
}

/// `formatted`, which says what `source` does without its comments, with
/// each comment of `source` where it was: above the same item, or after it
/// on its line.
///
/// # Errors
///
/// When either does not parse, or a comment has no place in `formatted`.
pub fn with_comments_of(source: &str, formatted: &str) -> SchemaResult<String> {
    let source = unix_lines(source);
    let source = source.as_str();
    let found = comments(source);
    if found.is_empty() {
        return Ok(formatted.to_string());
    }
    let old = items(source)?;
    let mut beside: HashMap<Option<&str>, Beside<'_>> = HashMap::new();
    let line_start = |at: usize| source[..at].rfind('\n').map_or(0, |n| n + 1);
    for comment in found {
        let text = &source[comment.clone()];
        let start = line_start(comment.start);
        let is_alone = source[start..comment.start].trim().is_empty();
        if !is_alone {
            // After the item that ends just before it.
            let ended = old
                .iter()
                .filter(|i| i.kind != Kind::Block && i.span.end <= comment.start)
                .max_by_key(|i| i.span.end)
                .filter(|i| source[i.span.end..comment.start].trim().is_empty())
                .filter(|i| i.span.end > start);
            if let Some(item) = ended {
                let place = beside.entry(Some(item.key.as_str())).or_default();
                if place.after.is_none() {
                    place.after = Some(text);
                    continue;
                }
            }
        }
        let inside = |i: &&Item| i.kind == Kind::Leaf && i.span.contains(&comment.start);
        let next = old
            .iter()
            .find(inside)
            .or_else(|| old.iter().find(|i| i.span.start > comment.start));
        let is_blank = |line: Option<&str>| line.is_some_and(|line| line.trim().is_empty());
        let before = is_alone && start > 0 && is_blank(source[..start].lines().next_back());
        let after = is_blank(source[comment.end..].lines().nth(1));
        beside
            .entry(next.map(|i| i.key.as_str()))
            .or_default()
            .above
            .push((text, before, after));
    }

    // By line of `formatted`.
    let new = items(formatted)?;
    let mut above: HashMap<usize, (&Item, &Beside<'_>)> = HashMap::new();
    let mut after: HashMap<usize, &str> = HashMap::new();
    let line_of = |at: usize| formatted[..at].matches('\n').count();
    let mut placed = HashSet::new();
    for item in &new {
        let Some(place) = beside.get(&Some(item.key.as_str())) else {
            continue;
        };
        placed.insert(item.key.as_str());
        if !place.above.is_empty() {
            above.insert(line_of(item.span.start), (item, place));
        }
        if let Some(text) = place.after {
            after.insert(line_of(item.span.end - 1), text);
        }
    }
    if let Some(lost) = beside.iter().find_map(|(key, place)| {
        let is_lost = key.is_some_and(|key| !placed.contains(key));
        let first = place.above.first().map(|(text, ..)| *text);
        is_lost.then(|| first.or(place.after)).flatten()
    }) {
        return Err(SchemaError::syntax(
            source.to_string(),
            0,
            0,
            format!("the comment `{lost}` has no place in the formatted file"),
        ));
    }

    let mut out: Vec<String> = Vec::new();
    let write = |out: &mut Vec<String>, place: &Beside<'_>, indent: &str, before_item: bool| {
        for (i, (text, before, after)) in place.above.iter().enumerate() {
            let follows_text = out
                .last()
                .is_some_and(|line| !line.is_empty() && !line.ends_with('{'));
            if *before && follows_text {
                out.push(String::new());
            }
            out.push(format!("{indent}{text}"));
            if *after && (before_item || i + 1 < place.above.len()) {
                out.push(String::new());
            }
        }
    };
    let lines = formatted.strip_suffix('\n').unwrap_or(formatted);
    // Not `lines()`: a string can hold other line endings.
    for (n, line) in lines.split('\n').enumerate().filter(|_| !lines.is_empty()) {
        if let Some((item, place)) = above.get(&n) {
            let mut indent = line[..line.len() - line.trim_start().len()].to_string();
            if item.kind == Kind::Close {
                indent.push_str("    ");
            }
            write(&mut out, place, &indent, item.kind != Kind::Close);
        }
        match after.get(&n) {
            Some(text) => out.push(format!("{line} {text}")),
            None => out.push(line.to_string()),
        }
    }
    if let Some(place) = beside.get(&None) {
        write(&mut out, place, "", false);
    }
    Ok(out.join("\n") + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comment_in_a_string_is_none() {
        let source = "a \"x // y\" // one\n\"\"\"\n// no\n\"\"\" \"q\\\" // z\" /// two \n//";
        let texts: Vec<&str> = comments(source).into_iter().map(|c| &source[c]).collect();
        assert_eq!(texts, ["// one", "/// two", "//"]);
    }

    #[test]
    fn a_comment_without_a_place_is_an_error() {
        let source = "model A {\n  id Int @id // key\n}\n";
        let error = with_comments_of(source, "model B {\n  id Int @id\n}\n").unwrap_err();
        assert!(error.to_string().contains("// key"), "{error}");
    }

    /// One in an argument list, and after an opening brace.
    #[test]
    fn a_comment_in_an_item_goes_above_it() {
        let source = "model A { // a\n  id Int @id\n  @@check( // c\n    id > 0 // d\n  )\n}\n";
        let formatted = "model A {\n    id Int @id\n\n    @@check(id > 0)\n}\n";
        assert_eq!(
            with_comments_of(source, formatted).unwrap(),
            "model A {\n    // a\n    id Int @id\n\n    // c\n    // d\n    @@check(id > 0)\n}\n"
        );
    }
}
