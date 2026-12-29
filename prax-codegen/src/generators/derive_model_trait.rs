//! Emit `impl prax_query::traits::Model` for a struct parsed by the derive.

use proc_macro2::TokenStream;
use quote::quote;
use syn::Ident;

/// The fields the `Model` trait has constants for.
#[derive(Default)]
pub struct SpecialFields<'a> {
    /// Name, expression, and whether it is stored.
    pub generated: &'a [(&'a str, &'a str, bool)],
    /// Name, kind, relation and field.
    pub aggregate: &'a [(&'a str, &'a str, &'a str, Option<&'a str>)],
    /// By column: the counter, and those it watches.
    pub change_counters: &'a [(String, Vec<String>)],
}

pub fn emit(
    model_name: &Ident,
    model_name_str: &str,
    table_name: &str,
    pk_columns: &[String],
    all_columns: &[String],
    special: &SpecialFields<'_>,
) -> TokenStream {
    let SpecialFields {
        generated: generated_fields,
        aggregate: aggregate_fields,
        change_counters,
    } = *special;
    let change_counters = change_counters_slice(change_counters);
    let pks = pk_columns.iter();
    let cols = all_columns.iter();

    // Build GENERATED_FIELDS literal: &[(&str, &str, bool)]
    let gen_entries = generated_fields.iter().map(|(field, expr, stored)| {
        quote! { (#field, #expr, #stored) }
    });

    // Build AGGREGATE_FIELDS literal: &[(&str, &str, &str, Option<&str>)]
    let agg_entries = aggregate_fields
        .iter()
        .map(|(field, kind, rel, opt_field)| {
            let opt_field_tokens = match opt_field {
                Some(f) => quote! { Some(#f) },
                None => quote! { None },
            };
            quote! { (#field, #kind, #rel, #opt_field_tokens) }
        });

    quote! {
        impl prax_query::traits::Model for #model_name {
            const MODEL_NAME: &'static str = #model_name_str;
            const TABLE_NAME: &'static str = #table_name;
            const PRIMARY_KEY: &'static [&'static str] = &[#(#pks),*];
            const COLUMNS: &'static [&'static str] = &[#(#cols),*];
            const GENERATED_FIELDS: &'static [(&'static str, &'static str, bool)] =
                &[#(#gen_entries),*];
            const AGGREGATE_FIELDS: &'static [(
                &'static str,
                &'static str,
                &'static str,
                Option<&'static str>,
            )] = &[#(#agg_entries),*];
            const CHANGE_COUNTERS: &'static [::prax_query::change_counter::ChangeCounter] =
                #change_counters;
        }
    }
}

/// The columns of `counters`, each with the columns it watches, as a slice of
/// `ChangeCounter`s.
pub fn change_counters_slice(counters: &[(String, Vec<String>)]) -> TokenStream {
    let counters = counters.iter().map(|(column, watches)| {
        quote! {
            ::prax_query::change_counter::ChangeCounter {
                column: #column,
                watches: &[#(#watches),*],
            }
        }
    });
    quote! { &[#(#counters),*] }
}

/// The change counters of a schema's `model`, by column.
pub fn schema_change_counters(model: &prax_schema::ast::Model) -> Vec<(String, Vec<String>)> {
    use super::model::column_name_of;
    let columns =
        |fields: Vec<&prax_schema::ast::Field>| fields.into_iter().map(column_name_of).collect();
    let counters = model.change_counters();
    counters
        .into_iter()
        .map(|(counter, watches)| (column_name_of(counter), columns(watches)))
        .collect()
}
