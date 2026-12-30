//! Lower a relation key inside `data:` to a
//! [`prax_query::nested::NestedWriteOp`] expression.
//!
//! Ten operator keys are recognised inside a relation block:
//!
//! - `create:` → `[{ ... }, ...]` — lowers each child block to a
//!   `Vec<(column, value)>` payload and emits
//!   [`NestedWriteOp::Create`] tokens.
//! - `connect:` / `disconnect:` / `delete:` → `[{ id: <pk> }, ...]` —
//!   lowers each child block to the PK value and emits
//!   [`NestedWriteOp::Connect`] / [`NestedWriteOp::Disconnect`] /
//!   [`NestedWriteOp::Delete`] tokens.
//! - `delete_many:` → a filter block `{ ... }` — emits
//!   [`NestedWriteOp::DeleteMany`].
//! - `update:` → `[{ where: { id: <pk> }, data: { ... } }, ...]` —
//!   emits [`NestedWriteOp::Update`] per entry.
//! - `update_many:` → `{ where: { ... }, data: { ... } }` — emits
//!   [`NestedWriteOp::UpdateMany`].
//! - `upsert:` → `[{ where: { id: <pk> }, create: { ... }, update: { ... } }, ...]` —
//!   emits [`NestedWriteOp::Upsert`] per entry.
//! - `set:` → `[{ id: <pk> }, ...]` — emits a single
//!   [`NestedWriteOp::Set`] carrying all PKs.
//! - `connect_or_create:` → `[{ where: { ... }, create: { ... } }, ...]` —
//!   emits [`NestedWriteOp::ConnectOrCreate`] per entry.
//!
//! Unknown operators get a did-you-mean against the full list.
//!
//! Remaining deferrals: composite-PK connect targets (the connect
//! executor takes a single `FilterValue`, so only the target's first
//! declared `@id` column is usable), multi-key `connect:` blocks, and
//! non-PK `@unique` lookup keys.
//!
//! Why this builds `NestedWriteOp` tokens inline rather than generating
//! intermediate `<Without>` / `<CreateNestedInput>` structs: the
//! consumers (`create!`, `update!`, `upsert!`) share this one DSL
//! pipeline, so an extra round of codegen would pay an upfront
//! type-explosion cost for no caller benefit.

use crate::casing::{Case, Casing};
use prax_schema::ast::{AttributeValue, Field, FieldType, KeyKind, RelationAttribute};
use prax_schema::{Model, ScalarType};
use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};

use super::LowerCtx;
use crate::generators::derive_model_trait::{change_counters_slice, schema_change_counters};
use crate::macros::dsl::ast::{DslBlock, DslField, DslValue};

/// One nested-write op emitted from a relation block in `data:`.
///
/// The macro consumer appends these as chained `.with(<expr>)` calls
/// on the `CreateOperation`.
#[derive(Debug)]
pub struct NestedRelationOp {
    /// Token stream evaluating to a `::prax_query::nested::NestedWriteOp`.
    pub op_expr: TokenStream,
}

/// Lower `<relation>: { create: [...], connect: [...] }` on the
/// create path.
///
/// Returns one or more [`NestedRelationOp`]s; the macro emits a
/// `.with(<expr>)` chain for each.
pub fn lower_create_relation(
    relation_field: &Field,
    value: &DslValue,
    parent_span: Span,
    ctx: &LowerCtx<'_>,
) -> syn::Result<Vec<NestedRelationOp>> {
    let DslValue::Block(block) = value else {
        return Err(syn::Error::new(
            parent_span,
            format!(
                "relation `{}` on `data:` expects a `{{ ... }}` block of nested-write operators (create:, connect:)",
                relation_field.name(),
            ),
        ));
    };

    // Resolve the target model and the FK column on it.
    let target_name = match &relation_field.field_type {
        FieldType::Model(n) => n.as_str(),
        _ => {
            return Err(syn::Error::new(
                parent_span,
                format!("field `{}` is not a relation field", relation_field.name(),),
            ));
        }
    };
    let target_model = ctx.schema.get_model(target_name).ok_or_else(|| {
        syn::Error::new(
            parent_span,
            format!(
                "relation `{}` references unknown target model `{}`",
                relation_field.name(),
                target_name
            ),
        )
    })?;

    let foreign_key = resolve_foreign_key(relation_field, ctx.model, target_model)?;

    let target_module_ident = format_ident!("{}", target_name.to_case(Case::Snake));
    let target_model_ident = format_ident!("{}", target_name);
    let target_input_ident = format_ident!("{}CreateInput", target_name);
    let target_table = target_model.table_name().to_string();
    // First PK column on the target. Composite-PK targets default to
    // their first declared `@id` column here — the plan's connect
    // executor only takes a single FilterValue, so composite-PK
    // connects are deferred until a later phase.
    let target_pk_column = target_model
        .id_fields()
        .into_iter()
        .next()
        .map(column_name_of)
        .ok_or_else(|| {
            syn::Error::new(
                parent_span,
                format!(
                    "target model `{target_name}` of relation `{}` has no `@id` column — \
                     nested connect/create requires a single-column primary key in phase 5b",
                    relation_field.name(),
                ),
            )
        })?;

    let relation_name_str = relation_field.name().to_string();

    let mut ops: Vec<NestedRelationOp> = Vec::new();

    for entry in &block.fields {
        let DslField::Pair { key, value, .. } = entry else {
            return Err(syn::Error::new(
                Span::call_site(),
                format!(
                    "nested relation block on `{}` does not support spread or conditional fields in phase 5b",
                    relation_field.name(),
                ),
            ));
        };

        let op_key = key.to_string();
        match op_key.as_str() {
            "create" => {
                let children = expect_list_of_blocks(value, &op_key, key.span())?;
                let target_ctx = ctx.for_model(target_model);
                let mut child_payloads: Vec<TokenStream> = Vec::with_capacity(children.len());
                for child_block in children {
                    // Lower the child block as a CreateInput of the target.
                    let input_expr =
                        super::data_input::lower_create_data(child_block, &target_ctx)?;
                    // Convert the CreateInput → Vec<(String, FilterValue)>
                    // via its `into_ir()` (CreatePayload).
                    child_payloads.push(quote! {
                        <#target_module_ident::#target_input_ident
                            as ::prax_query::inputs::CreateInput>::into_ir(#input_expr)
                    });
                }
                let op_expr = quote! {
                    ::prax_query::nested::NestedWriteOp::Create {
                        relation: #relation_name_str,
                        target_table: #target_table,
                        foreign_key: #foreign_key,
                        payload: ::std::vec![ #( #child_payloads ),* ],
                    }
                };
                ops.push(NestedRelationOp { op_expr });
                let _ = &target_model_ident;
            }
            "connect" => {
                let children = expect_list_of_blocks(value, &op_key, key.span())?;
                for child_block in children {
                    let pk_expr = lower_connect_pk(child_block, target_model, &target_pk_column)?;
                    let op_expr = quote! {
                        ::prax_query::nested::NestedWriteOp::Connect {
                            relation: #relation_name_str,
                            target_table: #target_table,
                            foreign_key: #foreign_key,
                            target_pk: #target_pk_column,
                            pk: ::core::convert::Into::<
                                ::prax_query::filter::FilterValue
                            >::into(#pk_expr),
                        }
                    };
                    ops.push(NestedRelationOp { op_expr });
                }
            }
            "disconnect" => {
                let children = expect_list_of_blocks(value, &op_key, key.span())?;
                for child_block in children {
                    let pk_expr = lower_connect_pk(child_block, target_model, &target_pk_column)?;
                    let op_expr = quote! {
                        ::prax_query::nested::NestedWriteOp::Disconnect {
                            relation: #relation_name_str,
                            target_table: #target_table,
                            foreign_key: #foreign_key,
                            target_pk: #target_pk_column,
                            pk: ::core::convert::Into::<
                                ::prax_query::filter::FilterValue
                            >::into(#pk_expr),
                        }
                    };
                    ops.push(NestedRelationOp { op_expr });
                }
            }
            "delete" => {
                let children = expect_list_of_blocks(value, &op_key, key.span())?;
                for child_block in children {
                    let pk_expr = lower_connect_pk(child_block, target_model, &target_pk_column)?;
                    let op_expr = quote! {
                        ::prax_query::nested::NestedWriteOp::Delete {
                            relation: #relation_name_str,
                            target_table: #target_table,
                            target_pk: #target_pk_column,
                            pk: ::core::convert::Into::<
                                ::prax_query::filter::FilterValue
                            >::into(#pk_expr),
                        }
                    };
                    ops.push(NestedRelationOp { op_expr });
                }
            }
            "delete_many" => {
                let DslValue::Block(filter_block) = value else {
                    return Err(syn::Error::new(
                        key.span(),
                        "`delete_many:` inside a relation expects a filter block `{ ... }`",
                    ));
                };
                let target_ctx = ctx.for_model(target_model);
                let where_expr =
                    super::where_input::lower_where_input_only(filter_block, &target_ctx)?;
                let op_expr = quote! {
                    ::prax_query::nested::NestedWriteOp::DeleteMany {
                        relation: #relation_name_str,
                        target_table: #target_table,
                        foreign_key: #foreign_key,
                        filter: <_ as ::prax_query::inputs::WhereInput>::into_ir(#where_expr),
                    }
                };
                ops.push(NestedRelationOp { op_expr });
            }
            "update" => {
                let children = expect_list_of_blocks(value, &op_key, key.span())?;
                let target_ctx = ctx.for_model(target_model);
                for child_block in children {
                    // Each entry is `{ where: { id: N }, data: { ... } }`.
                    let (pk_expr, data_expr) = extract_update_entry(
                        child_block,
                        target_model,
                        &target_pk_column,
                        &target_ctx,
                    )?;
                    let op_expr = quote! {
                        ::prax_query::nested::NestedWriteOp::Update {
                            relation: #relation_name_str,
                            target_table: #target_table,
                            target_pk: #target_pk_column,
                            pk: ::core::convert::Into::<
                                ::prax_query::filter::FilterValue
                            >::into(#pk_expr),
                            payload: <_ as ::prax_query::inputs::UpdateInput>::into_ir(#data_expr),
                        }
                    };
                    ops.push(NestedRelationOp { op_expr });
                }
            }
            "update_many" => {
                let DslValue::Block(entry_block) = value else {
                    return Err(syn::Error::new(
                        key.span(),
                        "`update_many:` inside a relation expects \
                         `{ where: { ... }, data: { ... } }`",
                    ));
                };
                let target_ctx = ctx.for_model(target_model);
                let (where_expr, data_expr) =
                    extract_update_many_entry(entry_block, &target_ctx, key.span())?;
                let op_expr = quote! {
                    ::prax_query::nested::NestedWriteOp::UpdateMany {
                        relation: #relation_name_str,
                        target_table: #target_table,
                        foreign_key: #foreign_key,
                        filter: <_ as ::prax_query::inputs::WhereInput>::into_ir(#where_expr),
                        payload: <_ as ::prax_query::inputs::UpdateInput>::into_ir(#data_expr),
                    }
                };
                ops.push(NestedRelationOp { op_expr });
            }
            "upsert" => {
                let children = expect_list_of_blocks(value, &op_key, key.span())?;
                let target_ctx = ctx.for_model(target_model);
                for child_block in children {
                    // Each entry is `{ where: { id: N }, create: { ... }, update: { ... } }`.
                    let (pk_expr, create_expr, update_expr) = extract_upsert_entry(
                        child_block,
                        target_model,
                        &target_pk_column,
                        &target_ctx,
                    )?;
                    let op_expr = quote! {
                        ::prax_query::nested::NestedWriteOp::Upsert {
                            relation: #relation_name_str,
                            target_table: #target_table,
                            foreign_key: #foreign_key,
                            target_pk: #target_pk_column,
                            pk: ::core::convert::Into::<
                                ::prax_query::filter::FilterValue
                            >::into(#pk_expr),
                            create_payload: <
                                #target_module_ident::#target_input_ident
                                as ::prax_query::inputs::CreateInput
                            >::into_ir(#create_expr),
                            update_payload: <_ as ::prax_query::inputs::UpdateInput>::into_ir(#update_expr),
                        }
                    };
                    ops.push(NestedRelationOp { op_expr });
                }
            }
            "set" => {
                let children = expect_list_of_blocks(value, &op_key, key.span())?;
                let mut pk_exprs: Vec<TokenStream> = Vec::with_capacity(children.len());
                for child_block in children {
                    let pk_expr = lower_connect_pk(child_block, target_model, &target_pk_column)?;
                    pk_exprs.push(quote! {
                        ::core::convert::Into::<::prax_query::filter::FilterValue>::into(#pk_expr)
                    });
                }
                let op_expr = quote! {
                    ::prax_query::nested::NestedWriteOp::Set {
                        relation: #relation_name_str,
                        target_table: #target_table,
                        foreign_key: #foreign_key,
                        target_pk: #target_pk_column,
                        set_pks: ::std::vec![ #( #pk_exprs ),* ],
                    }
                };
                ops.push(NestedRelationOp { op_expr });
            }
            "connect_or_create" => {
                let children = expect_list_of_blocks(value, &op_key, key.span())?;
                let target_ctx = ctx.for_model(target_model);
                for child_block in children {
                    // Each entry is `{ where: { ... }, create: { ... } }`.
                    let (where_expr, create_expr) =
                        extract_connect_or_create_entry(child_block, &target_ctx)?;
                    let op_expr = quote! {
                        ::prax_query::nested::NestedWriteOp::ConnectOrCreate {
                            relation: #relation_name_str,
                            target_table: #target_table,
                            foreign_key: #foreign_key,
                            where_filter: <_ as ::prax_query::inputs::WhereInput>::into_ir(#where_expr),
                            create_payload: <
                                #target_module_ident::#target_input_ident
                                as ::prax_query::inputs::CreateInput
                            >::into_ir(#create_expr),
                        }
                    };
                    ops.push(NestedRelationOp { op_expr });
                }
            }
            _ => {
                let candidates = vec![
                    "create".to_string(),
                    "connect".to_string(),
                    "connect_or_create".to_string(),
                    "disconnect".to_string(),
                    "delete".to_string(),
                    "delete_many".to_string(),
                    "set".to_string(),
                    "update".to_string(),
                    "update_many".to_string(),
                    "upsert".to_string(),
                ];
                let suggestion = crate::macros::validate::suggest(&op_key, &candidates);
                let msg = match suggestion {
                    Some(s) => format!(
                        "unknown nested operator `{op_key}` inside `data:` relation block `{}`. \
                         Did you mean `{s}`? Valid operators: create, connect, connect_or_create, \
                         disconnect, delete, delete_many, set, update, update_many, upsert.",
                        relation_field.name(),
                    ),
                    None => format!(
                        "unknown nested operator `{op_key}` inside `data:` relation block `{}`. \
                         Valid operators: create, connect, connect_or_create, disconnect, delete, \
                         delete_many, set, update, update_many, upsert.",
                        relation_field.name(),
                    ),
                };
                return Err(syn::Error::new(key.span(), msg));
            }
        }
    }

    let counters = schema_change_counters(target_model);
    if !counters.is_empty() {
        let counters = change_counters_slice(&counters);
        for op in &mut ops {
            let write = &op.op_expr;
            op.op_expr = quote! {
                ::prax_query::nested::NestedWriteOp::counted(#counters, #write)
            };
        }
    }

    Ok(ops)
}

fn expect_list_of_blocks<'a>(
    value: &'a DslValue,
    op_name: &str,
    span: Span,
) -> syn::Result<Vec<&'a DslBlock>> {
    match value {
        DslValue::List(items) => {
            let mut blocks: Vec<&DslBlock> = Vec::with_capacity(items.len());
            for item in items {
                let DslValue::Block(b) = item else {
                    return Err(syn::Error::new(
                        span,
                        format!(
                            "`{op_name}:` expects a list of `{{ ... }}` blocks; \
                             got a non-block list entry"
                        ),
                    ));
                };
                blocks.push(b);
            }
            Ok(blocks)
        }
        // Allow a single block as shorthand for `[{ ... }]` — Prisma accepts
        // both forms for HasOne relations.
        DslValue::Block(b) => Ok(vec![b]),
        _ => Err(syn::Error::new(
            span,
            format!(
                "`{op_name}:` expects a list of `{{ ... }}` blocks, e.g. \
                 `{op_name}: [{{ ... }}, {{ ... }}]`"
            ),
        )),
    }
}

/// Lower a `WhereUnique`-style block on the connect path to the PK
/// value expression.
///
/// Phase 5b accepts only single-column PK targets, and only the PK
/// column's name as the lookup key. Multi-column PKs and other
/// `@unique` columns are deferred.
fn lower_connect_pk(
    block: &DslBlock,
    target_model: &Model,
    target_pk_col: &str,
) -> syn::Result<TokenStream> {
    if block.fields.len() != 1 {
        return Err(syn::Error::new(
            Span::call_site(),
            format!(
                "phase 5b `connect:` expects exactly one key (`{target_pk_col}`) on target \
                 model `{}`. Multi-key connect targets are deferred.",
                target_model.name()
            ),
        ));
    }
    let DslField::Pair { key, value, .. } = &block.fields[0] else {
        return Err(syn::Error::new(
            Span::call_site(),
            "`connect:` block does not support spread or conditional fields in phase 5b",
        ));
    };

    let key_str = key.to_string();
    // Look up the field on the target model whose column matches the
    // declared key. We accept either the Rust field name or the
    // remapped column name (matches the `WhereUniqueInput` lookup).
    let field = target_model
        .get_field(&key_str)
        .or_else(|| {
            target_model
                .fields
                .values()
                .find(|f| column_name_of(f) == key_str)
        })
        .ok_or_else(|| {
            syn::Error::new(
                key.span(),
                format!(
                    "unknown field `{key_str}` on connect target `{}`",
                    target_model.name()
                ),
            )
        })?;

    let column = column_name_of(field);
    if column != target_pk_col {
        return Err(syn::Error::new(
            key.span(),
            format!(
                "phase 5b `connect:` only accepts the primary key column `{target_pk_col}`. \
                 Got `{column}`. Other `@unique` keys are deferred."
            ),
        ));
    }

    // Lower the value to an expression coerce-able to `FilterValue`.
    match value {
        DslValue::Lit(lit) => Ok(quote! { (#lit) }),
        DslValue::Bool(b) => Ok(quote! { #b }),
        DslValue::Expr(e) => Ok(quote! { (#e) }),
        DslValue::Path(p) => Ok(quote! { #p }),
        DslValue::BareIdent(id) => Err(syn::Error::new(
            id.span(),
            format!(
                "bare identifier `{id}` is not a valid PK value for `connect:`. \
                 Use a literal, path, or `@(expr)` escape."
            ),
        )),
        DslValue::Block(_) | DslValue::List(_) => Err(syn::Error::new(
            key.span(),
            "`connect:` PK value must be a literal, path, or `@(expr)` escape — \
             not a block or list",
        )),
    }
}

/// Pluck a single named pair out of a block, returning its value.
///
/// Used by [`extract_update_entry`] / [`extract_update_many_entry`] /
/// [`extract_upsert_entry`] to enforce that mutation operator entries
/// have exactly the expected key set with no extras.
fn take_named_field<'a>(
    block: &'a DslBlock,
    name: &str,
    op: &str,
    span: Span,
) -> syn::Result<&'a DslValue> {
    for f in &block.fields {
        if let DslField::Pair { key, value, .. } = f
            && key == name
        {
            return Ok(value);
        }
    }
    Err(syn::Error::new(
        span,
        format!("`{op}:` entry is missing required key `{name}:`"),
    ))
}

/// Reject any extra keys on a mutation operator entry beyond `expected`.
fn reject_extra_keys(block: &DslBlock, expected: &[&str], op: &str, span: Span) -> syn::Result<()> {
    for f in &block.fields {
        match f {
            DslField::Pair { key, .. } => {
                let key_str = key.to_string();
                if !expected.contains(&key_str.as_str()) {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unexpected key `{key_str}` on `{op}:` entry. Valid keys: {}.",
                            expected.join(", "),
                        ),
                    ));
                }
            }
            DslField::Spread { .. } | DslField::Conditional { .. } => {
                return Err(syn::Error::new(
                    span,
                    format!("`{op}:` entry does not support spread or conditional fields",),
                ));
            }
        }
    }
    Ok(())
}

/// Lower an `update:` list entry `{ where: { <pk>: V }, data: { ... } }`.
///
/// Returns the PK expression token stream and the lowered
/// `<Target>UpdateInput` constructor token stream.
fn extract_update_entry(
    block: &DslBlock,
    target_model: &Model,
    target_pk_col: &str,
    target_ctx: &LowerCtx<'_>,
) -> syn::Result<(TokenStream, TokenStream)> {
    reject_extra_keys(block, &["where", "data"], "update", Span::call_site())?;
    let where_value = take_named_field(block, "where", "update", Span::call_site())?;
    let data_value = take_named_field(block, "data", "update", Span::call_site())?;

    let DslValue::Block(where_block) = where_value else {
        return Err(syn::Error::new(
            Span::call_site(),
            "`update:` entry expects `where: { <pk>: <value> }`",
        ));
    };
    let DslValue::Block(data_block) = data_value else {
        return Err(syn::Error::new(
            Span::call_site(),
            "`update:` entry expects `data: { ... }`",
        ));
    };

    let pk_expr = lower_connect_pk(where_block, target_model, target_pk_col)?;
    let data_expr = super::data_input::lower_update_data(data_block, target_ctx)?;
    Ok((pk_expr, data_expr))
}

/// Lower the single `update_many:` block `{ where: { ... }, data: { ... } }`.
///
/// Returns the lowered `<Target>WhereInput` and `<Target>UpdateInput`
/// constructor token streams.
fn extract_update_many_entry(
    block: &DslBlock,
    target_ctx: &LowerCtx<'_>,
    span: Span,
) -> syn::Result<(TokenStream, TokenStream)> {
    reject_extra_keys(block, &["where", "data"], "update_many", span)?;
    let where_value = take_named_field(block, "where", "update_many", span)?;
    let data_value = take_named_field(block, "data", "update_many", span)?;

    let DslValue::Block(where_block) = where_value else {
        return Err(syn::Error::new(
            span,
            "`update_many:` entry expects `where: { ... }`",
        ));
    };
    let DslValue::Block(data_block) = data_value else {
        return Err(syn::Error::new(
            span,
            "`update_many:` entry expects `data: { ... }`",
        ));
    };

    let where_expr = super::where_input::lower_where_input_only(where_block, target_ctx)?;
    let data_expr = super::data_input::lower_update_data(data_block, target_ctx)?;
    Ok((where_expr, data_expr))
}

/// Lower an `upsert:` list entry
/// `{ where: { <pk>: V }, create: { ... }, update: { ... } }`.
///
/// Returns `(pk_expr, create_expr, update_expr)` token streams. The
/// `create` payload is lowered against `<Target>CreateInput` — the
/// FK column is omitted from the user-facing input and is appended at
/// executor time, so a vanilla CreateInput lowering is what we want.
fn extract_upsert_entry(
    block: &DslBlock,
    target_model: &Model,
    target_pk_col: &str,
    target_ctx: &LowerCtx<'_>,
) -> syn::Result<(TokenStream, TokenStream, TokenStream)> {
    reject_extra_keys(
        block,
        &["where", "create", "update"],
        "upsert",
        Span::call_site(),
    )?;
    let where_value = take_named_field(block, "where", "upsert", Span::call_site())?;
    let create_value = take_named_field(block, "create", "upsert", Span::call_site())?;
    let update_value = take_named_field(block, "update", "upsert", Span::call_site())?;

    let DslValue::Block(where_block) = where_value else {
        return Err(syn::Error::new(
            Span::call_site(),
            "`upsert:` entry expects `where: { <pk>: <value> }`",
        ));
    };
    let DslValue::Block(create_block) = create_value else {
        return Err(syn::Error::new(
            Span::call_site(),
            "`upsert:` entry expects `create: { ... }`",
        ));
    };
    let DslValue::Block(update_block) = update_value else {
        return Err(syn::Error::new(
            Span::call_site(),
            "`upsert:` entry expects `update: { ... }`",
        ));
    };

    let pk_expr = lower_connect_pk(where_block, target_model, target_pk_col)?;
    let create_expr = super::data_input::lower_create_data(create_block, target_ctx)?;
    let update_expr = super::data_input::lower_update_data(update_block, target_ctx)?;
    Ok((pk_expr, create_expr, update_expr))
}

/// Pull `{ where: <filter>, create: <create-payload> }` out of a single
/// `connect_or_create` entry.
///
/// The `where` block lowers via the target's `WhereInput` — any filter
/// shape is acceptable at codegen-time; semantics at runtime use the
/// resulting Filter directly. The `create` block lowers via the target's
/// `CreateInput`; the FK column is omitted from the user input and is
/// spliced in by the executor.
///
/// Returns `(where_expr, create_expr)` token streams.
fn extract_connect_or_create_entry(
    block: &DslBlock,
    target_ctx: &LowerCtx<'_>,
) -> syn::Result<(TokenStream, TokenStream)> {
    reject_extra_keys(
        block,
        &["where", "create"],
        "connect_or_create",
        Span::call_site(),
    )?;
    let where_value = take_named_field(block, "where", "connect_or_create", Span::call_site())?;
    let create_value = take_named_field(block, "create", "connect_or_create", Span::call_site())?;

    let DslValue::Block(where_block) = where_value else {
        return Err(syn::Error::new(
            Span::call_site(),
            "`connect_or_create:` entry expects `where: { ... }`",
        ));
    };
    let DslValue::Block(create_block) = create_value else {
        return Err(syn::Error::new(
            Span::call_site(),
            "`connect_or_create:` entry expects `create: { ... }`",
        ));
    };

    let where_expr = super::where_input::lower_where_input_only(where_block, target_ctx)?;
    let create_expr = super::data_input::lower_create_data(create_block, target_ctx)?;
    Ok((where_expr, create_expr))
}

/// The columns that join two models: `near` of the model a relation field is
/// in, `far` of the model it points to. One of them is the foreign key.
#[derive(Clone, PartialEq)]
struct JoinFields {
    near: Vec<String>,
    far: Vec<String>,
}

impl JoinFields {
    /// What `relation`, of a field of `model`, states: without `references`,
    /// the primary key of `target`.
    fn stated(relation: Option<&RelationAttribute>, target: &Model) -> Option<Self> {
        let relation = relation.filter(|r| !r.fields.is_empty())?;
        let names = |fields: &[_]| fields.iter().map(ToString::to_string).collect();
        let far = if relation.references.is_empty() {
            primary_key(target)
        } else {
            names(&relation.references)
        };
        let near = names(&relation.fields);
        Some(Self { near, far })
    }

    /// The same, seen from the other model.
    fn mirrored(self) -> Self {
        Self {
            near: self.far,
            far: self.near,
        }
    }
}

/// The names of the primary key's fields.
fn primary_key(model: &Model) -> Vec<String> {
    let mut keys = model.unique_key_sets().into_iter();
    keys.find(|k| k.kind == KeyKind::Id)
        .map(|k| k.fields)
        .unwrap_or_default()
}

/// Whether the foreign key is on the side of `join.far`: of `target`, not of
/// `parent`, where `field` is. `back` is the field on the other side, and
/// `stated_by` which of the two state the join.
///
/// `None` when the schema does not tell.
fn target_has_foreign_key(
    (field, parent): (&Field, &Model),
    (back, target): (Option<&Field>, &Model),
    join: &JoinFields,
    stated_by: (bool, bool),
) -> Option<bool> {
    // The rows of a list have the key.
    if field.is_list() {
        return Some(true);
    }
    if back.is_some_and(Field::is_list) {
        return Some(false);
    }
    // What a foreign key refers to is unique.
    let mut keys = parent.unique_key_sets().into_iter();
    if !keys.any(|k| k.fields == join.near) {
        return Some(false);
    }
    // This side can be what the other refers to. A wrong guess writes over
    // what identifies the target's row, so the rest is not to guess: whether
    // the target's column is unique does not tell, nor whether it may be null.
    let any = |model: &Model, names: &[String], is: fn(&Field) -> bool| {
        names.iter().any(|n| model.get_field(n).is_some_and(is))
    };
    let near_is_generated = any(parent, &join.near, makes_up_ids);
    let far_is_generated = any(target, &join.far, makes_up_ids);
    if far_is_generated && !near_is_generated {
        return Some(false);
    }
    // A row can do without the one that refers to it, and not without the one
    // it refers to.
    let back_is_required = back.is_some_and(|b| !b.is_optional());
    if !field.is_optional() && !back_is_required {
        return if near_is_generated { None } else { Some(false) };
    }
    if near_is_generated && !far_is_generated {
        return Some(true);
    }
    if any(parent, &join.near, Field::is_optional) && !any(target, &join.far, Field::is_optional) {
        return Some(false);
    }
    let share_primary_key = join.near == primary_key(parent) && join.far == primary_key(target);
    let this_can_do_without = field.is_optional() && back_is_required;
    match (stated_by, back) {
        ((true, false), Some(_)) => Some(false),
        // By convention, the side with the key states it.
        ((false, true), _) if this_can_do_without || !share_primary_key => Some(true),
        _ if this_can_do_without && !share_primary_key => Some(true),
        _ => None,
    }
}

/// Whether the database or prax makes up the values of `field`, which a
/// foreign key takes from another row. Any other default may do that.
fn makes_up_ids(field: &Field) -> bool {
    let default = field.extract_attributes().default;
    let generators = ["autoincrement", "uuid", "cuid", "cuid2", "nanoid", "ulid"];
    field.has_attribute("auto")
        || matches!(default, Some(AttributeValue::Function(name, _)) if generators.contains(&name.as_str()))
}

/// The foreign key column on `target_model` that `relation_field`, of
/// `parent_model`, stands for: what a nested write sets to the parent's
/// primary key.
///
/// An error when the parent has the foreign key itself: the target's column
/// is then what identifies it, and must not be written. So is a relation that
/// does not tell which side has it.
fn resolve_foreign_key(
    relation_field: &Field,
    parent_model: &Model,
    target_model: &Model,
) -> syn::Result<String> {
    let name = format!("{}.{}", parent_model.name(), relation_field.name());
    let target_name = target_model.name();
    let refuse = |problem: String| Err(syn::Error::new(Span::call_site(), problem));
    let own = relation_field.extract_attributes().relation;
    let relation_name = own.as_ref().and_then(|r| r.name.clone());
    let own_join = JoinFields::stated(own.as_ref(), target_model);

    // The fields that point back, each with its relation's name and the join
    // it states, seen from here.
    let backs: Vec<(&Field, Option<String>, Option<JoinFields>)> = target_model
        .fields
        .values()
        .filter(|f| {
            let is_itself = target_name == parent_model.name() && f.name() == relation_field.name();
            !is_itself && matches!(&f.field_type, FieldType::Model(m) if m == parent_model.name())
        })
        .map(|f| {
            let relation = f.extract_attributes().relation;
            let join = JoinFields::stated(relation.as_ref(), parent_model);
            let name = relation.and_then(|r| r.name);
            (f, name, join.map(JoinFields::mirrored))
        })
        .collect();
    let (same_name, _): (Vec<_>, Vec<_>) = backs
        .iter()
        .partition(|(_, name, _)| *name == relation_name);

    let (join, back, stated_by) = if let Some(join) = own_join {
        // The other side states the same columns, or none.
        let same: Vec<_> = backs
            .iter()
            .filter(|(.., back)| back.as_ref() == Some(&join))
            .collect();
        let back = same.iter().find(|(f, ..)| f.is_list()).or(same.first());
        if let Some((back, ..)) = back {
            (join, Some(*back), (true, true))
        } else {
            if relation_name.is_some()
                && let Some((back, ..)) = same_name.iter().find(|(.., join)| join.is_some())
            {
                return refuse(format!(
                    "`{name}` and `{target_name}.{}` are one relation, by its name, but state \
                     different fields",
                    back.name()
                ));
            }
            let silent = same_name.iter().find(|(.., join)| join.is_none());
            (join, silent.map(|(back, ..)| *back), (true, false))
        }
    } else if let Some(own) = own.filter(|r| !r.references.is_empty()) {
        // `references` alone: of a list, the column of the target.
        if !relation_field.is_list() {
            return refuse(format!(
                "`{name}` has `references` without `fields`, which does not tell which side has \
                 the foreign key"
            ));
        }
        let join = JoinFields {
            near: primary_key(parent_model),
            far: own.references.iter().map(ToString::to_string).collect(),
        };
        (join, None, (true, false))
    } else {
        let mut stated = same_name.iter().filter(|(.., join)| join.is_some());
        match (stated.next(), stated.next()) {
            (Some((back, _, Some(join))), None) => (join.clone(), Some(*back), (false, true)),
            (Some(_), Some(_)) => {
                return refuse(format!(
                    "`{name}` may be more than one relation of `{target_name}`: name both sides \
                     of each, `@relation(\"Name\", ...)`"
                ));
            }
            _ => {
                return refuse(format!(
                    "cannot resolve the foreign key of `{name}`: the field of `{target_name}` \
                     that refers back needs `@relation(fields: [...], references: [...])`"
                ));
            }
        }
    };

    let set = |fields: &[String]| {
        let fields: Vec<_> = fields.iter().map(|f| format!("`{f}`")).collect();
        fields.join(", ")
    };
    let sides = ((relation_field, parent_model), (back, target_model));
    match target_has_foreign_key(sides.0, sides.1, &join, stated_by) {
        Some(true) => {}
        Some(false) => {
            return refuse(format!(
                "`{name}` is by a foreign key of `{}` itself: set {} instead of writing through \
                 the relation",
                parent_model.name(),
                set(&join.near)
            ));
        }
        None => {
            return refuse(format!(
                "`{name}` joins {} of `{}` to {} of `{target_name}`, and either may be the \
                 foreign key: set it as a field instead of writing through the relation",
                set(&join.near),
                parent_model.name(),
                set(&join.far)
            ));
        }
    }

    // A nested write has one value: the parent's primary key.
    let primary = primary_key(parent_model);
    let [column] = join.far.as_slice() else {
        return refuse(not_by_primary_key(&name, parent_model));
    };
    if join.near != primary || (relation_field.is_list() && join.far == primary_key(target_model)) {
        return refuse(not_by_primary_key(&name, parent_model));
    }
    let field = target_model.get_field(column);
    Ok(field.map_or_else(|| column.clone(), column_name_of))
}

fn not_by_primary_key(name: &str, parent: &Model) -> String {
    format!(
        "`{name}` cannot be written through: a nested write sets one foreign key column to the \
         primary key of `{}`, and this relation is not by that",
        parent.name()
    )
}

/// Get the SQL column name for a field — honors `@map("col")`.
fn column_name_of(field: &Field) -> String {
    let attrs = field.extract_attributes();
    attrs.map.unwrap_or_else(|| field.name().to_string())
}

// Keep ScalarType used so we don't accidentally drop the import when
// refactoring.
#[allow(dead_code)]
const _SCALAR_USED: Option<ScalarType> = None;

#[cfg(test)]
mod tests {
    use super::*;
    use prax_schema::parse_schema;
    use quote::quote;

    const SCHEMA: &str = include_str!("../../../tests/fixtures/schema.prax");

    fn parsed_schema() -> prax_schema::Schema {
        let mut v = prax_schema::Validator::new();
        v.validate(parse_schema(SCHEMA).unwrap()).unwrap()
    }

    fn parse_block(tokens: TokenStream) -> DslBlock {
        syn::parse2::<DslBlock>(tokens).unwrap()
    }

    fn pretty(ts: TokenStream) -> String {
        ts.to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn lowers_nested_create_to_nested_write_op_create() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            create: [
                { title: "First", published: true },
                { title: "Second", published: false },
            ]
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("NestedWriteOp"), "got: {s}");
        assert!(s.contains("Create"), "got: {s}");
        assert!(s.contains("posts"), "got: {s}");
    }

    #[test]
    fn lowers_nested_connect_to_nested_write_op_connect() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            connect: [{ id: 42 }]
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("Connect"), "got: {s}");
        assert!(s.contains("target_pk"), "got: {s}");
        assert!(s.contains("42"), "got: {s}");
    }

    /// A nested write to a model with a counter carries it, by column.
    #[test]
    fn nested_writes_carry_the_targets_change_counters() {
        let schema = prax_schema::validate_schema(
            "model Team {\n  id Int @id\n  users User[]\n}\n\
             model User {\n  id Int @id\n  teamId Int?\n  hash String @map(\"password_hash\")\n  \
             epoch Int @default(0) @map(\"credential_epoch\") @increment_on_change([hash])\n  \
             team Team? @relation(fields: [teamId], references: [id])\n}\n",
        )
        .unwrap();
        let team = schema.get_model("Team").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &team);
        let field = team.get_field("users").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            update: [{ where: { id: 1 }, data: { hash: "x" } }],
            connect: [{ id: 2 }]
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 2);
        for op in ops {
            let s = pretty(op.op_expr);
            assert!(
                s.contains("counted (& [:: prax_query :: change_counter :: ChangeCounter { column : \"credential_epoch\" , watches : & [\"password_hash\"]"),
                "got: {s}"
            );
        }
    }

    /// A nested write is to the target's foreign key, by its column. When
    /// this model has the key, or it is not clear which key it is, there is
    /// none to write.
    #[test]
    fn nested_writes_need_the_targets_foreign_key() {
        let schema = prax_schema::validate_schema(
            r#"
model Team {
  id Int @id @auto
  users User[]
  badge Badge? @relation(fields: [id], references: [teamId])
  profile Profile?
}
model User {
  id Int @id
  teamId Int? @map("team_id")
  team Team? @relation(fields: [teamId], references: [id])
  written Post[] @relation("Written")
  reviewed Post[] @relation("Reviewed")
}
model Badge {
  teamId Int @id @map("team_id")
  team Team @relation(fields: [teamId], references: [id])
}
model Profile {
  id Int @id
  teamId Int @unique
  team Team @relation(fields: [teamId], references: [id])
}
model Post {
  id Int @id
  authorId Int
  reviewerId Int? @map("reviewer_id")
  author User @relation("Written", fields: [authorId], references: [id])
  reviewer User? @relation("Reviewed", fields: [reviewerId], references: [id])
}
model Emp {
  id Int @id
  mentorId Int? @unique
  bossId Int?
  mentor Emp? @relation("Mentor", fields: [mentorId], references: [id])
  mentee Emp? @relation("Mentor")
  boss Emp? @relation("Boss", fields: [bossId], references: [id])
  reports Emp[] @relation("Boss")
}
model Lang {
  code Int
  pack Pack? @relation(fields: [code], references: [langCode])
  @@id([code])
}
model Pack {
  id Int @id
  langCode Int @unique @map("lang_code")
  lang Lang @relation(fields: [langCode], references: [code])
}
model Org {
  a Int
  b Int
  items Item[]
  @@id([a, b])
}
model Item {
  id Int @id
  a Int
  b Int
  org Org @relation(fields: [a, b], references: [a, b])
}
model Shop {
  id Int @id
  code Int @unique
  sales Sale[]
}
model Sale {
  id Int @id
  shopCode Int
  shop Shop @relation(fields: [shopCode], references: [code])
}
"#,
        )
        .unwrap();
        let resolve = |model: &str, field: &str| {
            let model = schema.get_model(model).unwrap();
            let field = model.get_field(field).unwrap();
            let FieldType::Model(target) = &field.field_type else {
                panic!("{field:?}");
            };
            resolve_foreign_key(field, model, schema.get_model(target).unwrap())
        };
        for (model, field, column) in [
            ("Team", "users", "team_id"),
            ("Team", "badge", "team_id"),
            ("Team", "profile", "teamId"),
            ("User", "written", "authorId"),
            ("User", "reviewed", "reviewer_id"),
            ("Emp", "mentee", "mentorId"),
            ("Emp", "reports", "bossId"),
            ("Lang", "pack", "lang_code"),
        ] {
            assert_eq!(resolve(model, field).unwrap(), column, "{model}.{field}");
        }
        for (model, field, problem) in [
            ("User", "team", "set `teamId`"),
            ("Badge", "team", "set `teamId`"),
            ("Profile", "team", "set `teamId`"),
            ("Post", "reviewer", "set `reviewerId`"),
            ("Emp", "mentor", "set `mentorId`"),
            ("Emp", "boss", "set `bossId`"),
            ("Pack", "lang", "set `langCode`"),
            ("Item", "org", "set `a`, `b`"),
            // The one value a nested write has is the parent's primary key.
            ("Org", "items", "primary key"),
            ("Shop", "sales", "primary key"),
        ] {
            let error = resolve(model, field).expect_err(field).to_string();
            assert!(error.contains(problem), "{model}.{field}: {error}");
        }
    }

    /// `A.<field>` of `schema`: the foreign key a nested write sets.
    fn key_of(schema: &str, field: &str) -> Result<String, String> {
        let schema = parse_schema(schema).unwrap();
        let a = schema.get_model("A").unwrap();
        let field = a.get_field(field).unwrap();
        let FieldType::Model(target) = &field.field_type else {
            panic!("{field:?}");
        };
        let target = schema.get_model(target).unwrap();
        resolve_foreign_key(field, a, target).map_err(|e| e.to_string())
    }

    /// The columns a side states go before the names of the relations.
    #[test]
    fn a_stated_foreign_key_is_the_one_written() {
        let a = "model A {\n  id Int @id @auto\n  \
                 xs B[] @relation(fields: [id], references: [x_id])\n  \
                 ys B[] @relation(fields: [id], references: [y_id])\n  \
                 zs B[] @relation(\"Z\", fields: [id], references: [y_id])\n}\n\n";
        let b = "model B {\n  id Int @id @auto\n  x_id Int\n  y_id Int\n  ";
        let x = "x A @relation(fields: [x_id], references: [id])\n  ";
        for y in [
            "",
            "y A @relation(fields: [y_id], references: [id])\n",
            "y A @relation(\"Y\", fields: [y_id], references: [id])\n",
        ] {
            let schema = format!("{a}{b}{x}{y}}}\n");
            assert_eq!(key_of(&schema, "xs").unwrap(), "x_id", "{schema}");
            assert_eq!(key_of(&schema, "ys").unwrap(), "y_id", "{schema}");
        }
        // The two sides of one relation, by its name, that disagree.
        let z = "z A @relation(\"Z\", fields: [x_id], references: [id])\n";
        let error = key_of(&format!("{a}{b}{z}}}\n"), "zs").unwrap_err();
        assert!(error.contains("different fields"), "{error}");
    }

    /// Between two single rows that both state the columns, the keys tell
    /// which has the foreign key.
    #[test]
    fn a_one_to_one_foreign_key_is_found_by_the_keys() {
        // `A.b`, its relation to `B.key`, and `B.a` back.
        let schema = |id: &str, b: &str, key: &str, a: &str| {
            format!(
                "model A {{\n  id Int @id {id}\n  \
                 b {b} @relation(fields: [id], references: [key])\n}}\n\n\
                 model B {{\n  key {key}\n  \
                 a {a} @relation(fields: [key], references: [id])\n}}\n"
            )
        };
        for (id, b, key, a) in [
            ("@auto", "B?", "Int? @unique", "A?"),
            ("@auto", "B", "Int @unique", "A"),
            ("@auto", "B?", "Int @id", "A"),
            ("@default(autoincrement())", "B?", "Int @id", "A"),
            ("", "B?", "Int @unique", "A"),
            ("", "B?", "Int? @unique", "A"),
            ("", "B?", "Int", "A"),
        ] {
            let schema = schema(id, b, key, a);
            assert_eq!(key_of(&schema, "b").as_deref(), Ok("key"), "{schema}");
        }
        for (id, b, key, a, problem) in [
            // The generated one is not the foreign key.
            ("", "B?", "Int @id @auto", "A", "set `id`"),
            ("", "B", "Int @unique", "A?", "set `id`"),
            // `B` may be what `A` refers to, by a natural key.
            ("", "B?", "Int? @unique", "A?", "either may be"),
            ("", "B", "Int? @unique", "A", "either may be"),
            ("", "B?", "Int @unique", "A?", "either may be"),
            ("", "B", "Int @unique", "A", "either may be"),
            ("", "B?", "Int @id", "A", "either may be"),
            ("", "B", "Int @id", "A?", "set `id`"),
            ("@auto", "B?", "Int @id @auto", "A", "either may be"),
        ] {
            let schema = schema(id, b, key, a);
            let error = key_of(&schema, "b").expect_err(&schema);
            assert!(error.contains(problem), "{schema}{error}");
        }
    }

    /// The other side may be missing, or not say how it is joined.
    #[test]
    fn a_foreign_key_is_found_from_one_side() {
        for (b, key, a) in [
            (
                "B? @relation(fields: [id], references: [key])",
                "Int? @unique",
                "",
            ),
            (
                "B? @relation(fields: [id], references: [key])",
                "Int @unique",
                "",
            ),
            ("B? @relation(fields: [id], references: [key])", "Int", ""),
            ("B[] @relation(references: [key])", "Int", ""),
            (
                "B?",
                "Int @id",
                "a A @relation(fields: [key], references: [id])",
            ),
            ("B[]", "Int", "a A @relation(fields: [key])"),
        ] {
            let schema = format!(
                "model A {{\n  id Int @id @auto\n  b {b}\n}}\n\n\
                 model B {{\n  key {key}\n  {a}\n}}\n"
            );
            assert_eq!(key_of(&schema, "b").as_deref(), Ok("key"), "{schema}");
        }
        for (key, b, back) in [
            // The other side states this one's foreign key.
            (
                "Int?",
                "B?",
                "a A[] @relation(fields: [key], references: [b_id])",
            ),
            (
                "Int? @unique",
                "B?",
                "a A? @relation(fields: [key], references: [b_id])",
            ),
            (
                "Int?",
                "B? @relation(fields: [b_id], references: [key])",
                "",
            ),
            ("Int?", "B? @relation(fields: [b_id])", "a A[]"),
        ] {
            let schema = format!(
                "model A {{\n  id Int @id\n  b_id {key}\n  b {b}\n}}\n\n\
                 model B {{\n  key Int @id\n  {back}\n}}\n"
            );
            let error = key_of(&schema, "b").expect_err(&schema);
            assert!(error.contains("set `b_id`"), "{schema}{error}");
        }
        // Without `fields`, `references` may be of either side.
        let schema = "model A {\n  id Int @id\n  b_id Int?\n  \
                      b B? @relation(references: [id])\n}\n\nmodel B {\n  id Int @id\n}\n";
        assert!(key_of(schema, "b").is_err());
    }

    /// A foreign key that is a primary key may refer to any unique column:
    /// writing that would change what the other row is.
    #[test]
    fn a_natural_key_is_not_taken_for_a_foreign_key() {
        for email in ["String", "String?", "String @unique", "String? @unique"] {
            for user in ["User", "User?"] {
                for back in [
                    "",
                    "sub Sub?",
                    "sub Sub? @relation(fields: [email], references: [email])",
                    "sub Sub[] @relation(fields: [email], references: [email])",
                ] {
                    let schema = format!(
                        "model A {{\n  email String @id\n  \
                         user {user} @relation(fields: [email], references: [email])\n}}\n\n\
                         model User {{\n  id Int @id @auto\n  email {email}\n  {back}\n}}\n"
                    )
                    .replace("Sub", "A");
                    assert!(key_of(&schema, "user").is_err(), "{schema}");
                }
            }
        }
    }

    /// The default of a foreign key that both rows share does not make it the
    /// key referred to.
    #[test]
    fn a_shared_key_with_a_default_is_still_a_foreign_key() {
        for default in ["dbgenerated(\"current_tenant()\")", "uuid()", "now()"] {
            for back in [
                "",
                "b B?",
                "b B? @relation(fields: [id], references: [a_id])",
            ] {
                let schema = format!(
                    "model A {{\n  a_id Int @id @default({default})\n  \
                     t T @relation(fields: [a_id], references: [id])\n}}\n\n\
                     model T {{\n  id Int @id\n  {back}\n}}\n"
                )
                .replace("B?", "A?");
                assert!(key_of(&schema, "t").is_err(), "{schema}");
            }
        }
    }

    /// Of the two sides of a relation, at most one can be written through,
    /// whatever their keys are like and whichever of them states the join.
    #[test]
    fn only_one_side_of_a_relation_is_written_through() {
        let keys = [
            "Int",
            "Int?",
            "Int @unique",
            "Int? @unique",
            "Int @id",
            "Int @id @auto",
            "Int @id @default(dbgenerated(\"f()\"))",
        ];
        let mut writable = 0;
        for (a_key, b_key) in keys.iter().flat_map(|a| keys.iter().map(move |b| (a, b))) {
            for (b, a) in ["B", "B?", "B[]"]
                .iter()
                .flat_map(|b| ["A", "A?", "A[]"].iter().map(move |a| (b, a)))
            {
                for (a_states, b_states) in [(true, true), (true, false), (false, true)] {
                    let states = |yes: bool, own: &str, other: &str| match yes {
                        true => format!("@relation(fields: [{own}], references: [{other}])"),
                        false => String::new(),
                    };
                    let schema = format!(
                        "model A {{\n  x {a_key}\n  b {b} {}\n}}\n\n\
                         model B {{\n  y {b_key}\n  a {a} {}\n}}\n",
                        states(a_states, "x", "y"),
                        states(b_states, "y", "x"),
                    );
                    let parsed = parse_schema(&schema).unwrap();
                    let [ma, mb] = ["A", "B"].map(|m| parsed.get_model(m).unwrap());
                    let from_a = resolve_foreign_key(ma.get_field("b").unwrap(), ma, mb);
                    let from_b = resolve_foreign_key(mb.get_field("a").unwrap(), mb, ma);
                    assert!(from_a.is_err() || from_b.is_err(), "{schema}");
                    writable += usize::from(from_a.is_ok() || from_b.is_ok());
                }
            }
        }
        assert!(writable > 0);
    }

    /// Two relations to one model, not told apart.
    #[test]
    fn a_nested_write_does_not_guess_its_foreign_key() {
        let schema = parse_schema(
            "model A {\n  id Int @id\n  bs B[]\n}\n\
             model B {\n  id Int @id\n  xId Int\n  yId Int\n  \
             x A @relation(fields: [xId], references: [id])\n  \
             y A @relation(fields: [yId], references: [id])\n}\n",
        )
        .unwrap();
        let a = schema.get_model("A").unwrap();
        let error = resolve_foreign_key(
            a.get_field("bs").unwrap(),
            a,
            schema.get_model("B").unwrap(),
        );
        assert!(error.unwrap_err().to_string().contains("more than one"));
    }

    #[test]
    fn unknown_op_inside_relation_block_suggests_create() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            creat: [{ title: "x" }]
        })));
        let err = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown nested operator"), "got: {msg}");
        // suggest should mention "create" as a fix
        assert!(msg.contains("create"), "got: {msg}");
    }

    #[test]
    fn lowers_nested_disconnect_to_nested_write_op_disconnect() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            disconnect: [{ id: 42 }]
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("Disconnect"), "got: {s}");
        assert!(s.contains("foreign_key"), "got: {s}");
        assert!(s.contains("42"), "got: {s}");
    }

    #[test]
    fn lowers_nested_delete_to_nested_write_op_delete() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            delete: [{ id: 7 }]
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("Delete"), "got: {s}");
        assert!(s.contains("target_pk"), "got: {s}");
        assert!(s.contains("7"), "got: {s}");
    }

    #[test]
    fn lowers_nested_delete_many_to_nested_write_op_delete_many() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            delete_many: { published: false }
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("DeleteMany"), "got: {s}");
        assert!(s.contains("filter"), "got: {s}");
    }

    #[test]
    fn lowers_nested_set_to_nested_write_op() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            set: [{ id: 1 }, { id: 2 }]
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("NestedWriteOp :: Set"), "got: {s}");
        assert!(s.contains("set_pks"), "got: {s}");
    }

    #[test]
    fn lowers_nested_set_with_empty_list() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            set: []
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("NestedWriteOp :: Set"), "got: {s}");
        // Empty vec — the macro emits `::std::vec![]`
    }

    #[test]
    fn lowers_nested_connect_or_create_to_nested_write_op() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            connect_or_create: [{ where: { id: 1 }, create: { title: "x" } }]
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("ConnectOrCreate"), "got: {s}");
        assert!(s.contains("where_filter"), "got: {s}");
        assert!(s.contains("create_payload"), "got: {s}");
    }

    #[test]
    fn lowers_nested_update_to_nested_write_op_update() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            update: [{ where: { id: 1 }, data: { title: "renamed" } }]
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("NestedWriteOp"), "got: {s}");
        assert!(s.contains("Update"), "got: {s}");
        assert!(s.contains("target_pk"), "got: {s}");
        assert!(s.contains("payload"), "got: {s}");
        assert!(s.contains("UpdateInput"), "got: {s}");
    }

    #[test]
    fn lowers_nested_update_many_to_nested_write_op_update_many() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            update_many: { where: { published: false }, data: { title: "x" } }
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("UpdateMany"), "got: {s}");
        assert!(s.contains("foreign_key"), "got: {s}");
        assert!(s.contains("filter"), "got: {s}");
        assert!(s.contains("payload"), "got: {s}");
    }

    #[test]
    fn lowers_nested_upsert_to_nested_write_op_upsert() {
        let schema = parsed_schema();
        let user = schema.get_model("User").unwrap().clone();
        let ctx = LowerCtx::new(&schema, &user);
        let field = user.get_field("posts").unwrap();
        let value = DslValue::Block(parse_block(quote!({
            upsert: [{
                where: { id: 99 },
                create: { title: "new", published: true },
                update: { title: "x" }
            }]
        })));
        let ops = lower_create_relation(field, &value, Span::call_site(), &ctx).unwrap();
        assert_eq!(ops.len(), 1);
        let s = pretty(ops[0].op_expr.clone());
        assert!(s.contains("Upsert"), "got: {s}");
        assert!(s.contains("target_pk"), "got: {s}");
        assert!(s.contains("create_payload"), "got: {s}");
        assert!(s.contains("update_payload"), "got: {s}");
        assert!(s.contains("99"), "got: {s}");
    }
}
