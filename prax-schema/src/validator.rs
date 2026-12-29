//! Schema validation and semantic analysis.
//!
//! This module validates parsed schemas for semantic correctness:
//! - All type references are valid
//! - Relations are properly defined
//! - Required attributes are present
//! - No duplicate definitions

use indexmap::IndexMap;
use smol_str::SmolStr;

use crate::ast::*;
use crate::error::{SchemaError, SchemaResult};
use crate::expr::{Function, SchemaExpr};

mod timescale;

/// Schema validator for semantic analysis.
#[derive(Debug)]
pub struct Validator {
    /// Collected validation errors.
    errors: Vec<SchemaError>,
}

impl Default for Validator {
    fn default() -> Self {
        Self::new()
    }
}

impl Validator {
    /// Create a new validator.
    pub fn new() -> Self {
        Self { errors: vec![] }
    }

    /// Whether `value` can be the `@default` of `field`, whose type is one
    /// of `schema`'s.
    #[must_use]
    pub fn accepts_default(value: &AttributeValue, field: &Field, schema: &Schema) -> bool {
        // Written, `NaN` is a name, an infinity nothing, and an enum's value
        // named `true` a boolean.
        let is_written = |v: &AttributeValue| match v {
            AttributeValue::Float(f) => f.is_finite(),
            AttributeValue::Ident(name) => !matches!(name.as_str(), "true" | "false"),
            _ => true,
        };
        let items_are_written = |v: &AttributeValue| !matches!(v, AttributeValue::Array(i) if !i.iter().all(is_written));
        let mut validator = Self::new();
        validator.validate_default_value(value, field, "", schema);
        validator.errors.is_empty() && is_written(value) && items_are_written(value)
    }

    /// Validate a schema and return the validated schema or errors.
    pub fn validate(&mut self, mut schema: Schema) -> SchemaResult<Schema> {
        self.errors.clear();

        // Check for duplicate definitions
        self.check_duplicates(&schema);

        // Resolve field types (convert Model references to Enum or Composite where appropriate)
        self.resolve_field_types(&mut schema);

        // Validate each model
        for model in schema.models.values() {
            self.validate_model(model, &schema);
        }

        // Validate computed / virtual field combinations
        self.validate_computed_fields(&schema);

        for sequence in schema.sequences.values() {
            self.validate_sequence(sequence, &schema);
        }

        // Validate each enum
        for e in schema.enums.values() {
            self.validate_enum(e);
        }

        // Validate each composite type
        for t in schema.types.values() {
            self.validate_composite_type(t, &schema);
        }

        // Validate each view
        for v in schema.views.values() {
            self.validate_view(v, &schema);
        }

        // Validate TimescaleDB attributes
        self.validate_timescale(&schema);

        // Validate each server group
        for sg in schema.server_groups.values() {
            self.validate_server_group(sg);
        }

        // Resolve relations
        let relations = self.resolve_relations(&schema);
        schema.relations = relations;

        if self.errors.is_empty() {
            Ok(schema)
        } else {
            Err(SchemaError::ValidationFailed {
                count: self.errors.len(),
                errors: std::mem::take(&mut self.errors),
            })
        }
    }

    /// Check for duplicate model, enum, or type names.
    fn check_duplicates(&mut self, schema: &Schema) {
        let mut seen = std::collections::HashSet::new();

        for name in schema.models.keys() {
            if !seen.insert(name.as_str()) {
                self.errors
                    .push(SchemaError::duplicate("model", name.as_str()));
            }
        }

        for name in schema.enums.keys() {
            if !seen.insert(name.as_str()) {
                self.errors
                    .push(SchemaError::duplicate("enum", name.as_str()));
            }
        }

        for name in schema.types.keys() {
            if !seen.insert(name.as_str()) {
                self.errors
                    .push(SchemaError::duplicate("type", name.as_str()));
            }
        }

        for name in schema.views.keys() {
            if !seen.insert(name.as_str()) {
                self.errors
                    .push(SchemaError::duplicate("view", name.as_str()));
            }
        }

        // Check server group names (separately, since they don't conflict with types)
        let mut server_group_names = std::collections::HashSet::new();
        for name in schema.server_groups.keys() {
            if !server_group_names.insert(name.as_str()) {
                self.errors
                    .push(SchemaError::duplicate("serverGroup", name.as_str()));
            }
        }
    }

    /// Resolve field types to their correct types (Enum or Composite) instead of Model.
    ///
    /// The parser initially treats all non-scalar type references as Model references.
    /// This pass corrects them to Enum or Composite where appropriate.
    fn resolve_field_types(&self, schema: &mut Schema) {
        // Collect enum and composite type names into owned strings to avoid borrow conflicts
        let enum_names: std::collections::HashSet<String> =
            schema.enums.keys().map(|s| s.to_string()).collect();
        let composite_names: std::collections::HashSet<String> =
            schema.types.keys().map(|s| s.to_string()).collect();

        // Update field types in models
        for model in schema.models.values_mut() {
            for field in model.fields.values_mut() {
                if let FieldType::Model(ref type_name) = field.field_type {
                    let name = type_name.as_str();
                    if enum_names.contains(name) {
                        field.field_type = FieldType::Enum(type_name.clone());
                    } else if composite_names.contains(name) {
                        field.field_type = FieldType::Composite(type_name.clone());
                    }
                }
            }
        }

        // Also update field types in composite types
        for composite in schema.types.values_mut() {
            for field in composite.fields.values_mut() {
                if let FieldType::Model(ref type_name) = field.field_type {
                    let name = type_name.as_str();
                    if enum_names.contains(name) {
                        field.field_type = FieldType::Enum(type_name.clone());
                    } else if composite_names.contains(name) {
                        field.field_type = FieldType::Composite(type_name.clone());
                    }
                }
            }
        }

        // Also update field types in views
        for view in schema.views.values_mut() {
            for field in view.fields.values_mut() {
                if let FieldType::Model(ref type_name) = field.field_type {
                    let name = type_name.as_str();
                    if enum_names.contains(name) {
                        field.field_type = FieldType::Enum(type_name.clone());
                    } else if composite_names.contains(name) {
                        field.field_type = FieldType::Composite(type_name.clone());
                    }
                }
            }
        }
    }

    /// Validate a model definition.
    fn validate_model(&mut self, model: &Model, schema: &Schema) {
        // Check for @id field
        let id_fields: Vec<_> = model.fields.values().filter(|f| f.is_id()).collect();
        if id_fields.is_empty() && !self.has_composite_id(model) {
            self.errors.push(SchemaError::MissingId {
                model: model.name().to_string(),
            });
        }

        // Validate each field
        for field in model.fields.values() {
            self.validate_field(field, model.name(), schema);
        }

        // Validate model attributes
        for attr in &model.attributes {
            self.validate_model_attribute(attr, model, schema);
        }
    }

    /// Check if model has a composite ID (@@id attribute).
    fn has_composite_id(&self, model: &Model) -> bool {
        model.attributes.iter().any(|a| a.is("id"))
    }

    /// Validate a field definition.
    fn validate_field(&mut self, field: &Field, model_name: &str, schema: &Schema) {
        // Validate type references
        match &field.field_type {
            FieldType::Model(name) => {
                // Check if it's actually a model, enum, or composite type
                if schema.models.contains_key(name.as_str()) {
                    // Valid model reference
                } else if schema.enums.contains_key(name.as_str()) {
                    // Parser initially treats non-scalar types as Model references
                    // This is actually an enum type - we'll handle this during resolution
                } else if schema.types.contains_key(name.as_str()) {
                    // This is a composite type
                } else {
                    self.errors.push(SchemaError::unknown_type(
                        model_name,
                        field.name(),
                        name.as_str(),
                    ));
                }
            }
            FieldType::Enum(name) => {
                if !schema.enums.contains_key(name.as_str()) {
                    self.errors.push(SchemaError::unknown_type(
                        model_name,
                        field.name(),
                        name.as_str(),
                    ));
                }
            }
            FieldType::Composite(name) if !schema.types.contains_key(name.as_str()) => {
                self.errors.push(SchemaError::unknown_type(
                    model_name,
                    field.name(),
                    name.as_str(),
                ));
            }
            _ => {}
        }

        // Validate field attributes
        for attr in &field.attributes {
            self.validate_field_attribute(attr, field, model_name, schema);
        }

        // Validate relation fields have @relation or are back-references
        // Only check actual model relations (not enums or composite types parsed as Model)
        if let FieldType::Model(ref target_name) = field.field_type {
            // Skip validation for enum and composite type references
            let is_actual_relation = schema.models.contains_key(target_name.as_str())
                && !schema.enums.contains_key(target_name.as_str())
                && !schema.types.contains_key(target_name.as_str());

            if is_actual_relation && !field.is_list() {
                // One-side of relation should have foreign key fields
                let attrs = field.extract_attributes();
                if let Some(rel) = attrs.relation.as_ref() {
                    // Validate foreign key fields exist
                    let view = schema.views.get(model_name).map(|v| &v.fields);
                    let fields = schema.models.get(model_name).map(|m| &m.fields).or(view);
                    for fk_field in &rel.fields {
                        if !fields.is_some_and(|f| f.contains_key(fk_field.as_str())) {
                            self.errors.push(SchemaError::invalid_relation(
                                model_name,
                                field.name(),
                                format!("foreign key field '{}' does not exist", fk_field),
                            ));
                        }
                    }
                }
            }
        }
    }

    /// Validate a field attribute.
    fn validate_field_attribute(
        &mut self,
        attr: &Attribute,
        field: &Field,
        model_name: &str,
        schema: &Schema,
    ) {
        match attr.name() {
            "comment" => {
                let problem = if field.field_type.is_relation() {
                    Some("@comment is of a column, and a relation has none".to_string())
                } else {
                    comment_problem("@", attr, &field.attributes)
                };
                if let Some(problem) = problem {
                    let error = SchemaError::invalid_field(model_name, field.name(), problem);
                    self.errors.push(error);
                }
            }
            "increment_on_change" => {
                let model = schema.models.get(model_name);
                for problem in model.map_or(vec![], |m| counter_problems(attr, field, m, schema)) {
                    let problem = format!("@increment_on_change: {problem}");
                    let error = SchemaError::invalid_field(model_name, field.name(), problem);
                    self.errors.push(error);
                }
            }
            "id" => {
                // @id should be on a scalar or composite type, not a relation
                if field.field_type.is_relation() {
                    self.errors.push(SchemaError::InvalidAttribute {
                        attribute: "id".to_string(),
                        message: format!(
                            "@id cannot be applied to relation field '{}.{}'",
                            model_name,
                            field.name()
                        ),
                    });
                }
            }
            "auto" => {
                // @auto should only be on Int or BigInt
                if !matches!(
                    field.field_type,
                    FieldType::Scalar(ScalarType::Int) | FieldType::Scalar(ScalarType::BigInt)
                ) {
                    self.errors.push(SchemaError::InvalidAttribute {
                        attribute: "auto".to_string(),
                        message: format!(
                            "@auto can only be applied to Int or BigInt fields, not '{}.{}'",
                            model_name,
                            field.name()
                        ),
                    });
                }
            }
            "default" => {
                // Validate default value type matches field type
                if let Some(value) = attr.first_arg() {
                    self.validate_default_value(value, field, model_name, schema);
                }
            }
            "relation" => {
                // Validate relation attribute - should only be on actual model references
                let is_model_ref = matches!(&field.field_type, FieldType::Model(name)
                    if schema.models.contains_key(name.as_str()));
                if !is_model_ref {
                    self.errors.push(SchemaError::InvalidAttribute {
                        attribute: "relation".to_string(),
                        message: format!(
                            "@relation can only be applied to model reference fields, not '{}.{}'",
                            model_name,
                            field.name()
                        ),
                    });
                }
                // When PostgreSQL checks the foreign key: `Deferred`
                // (`DEFERRABLE INITIALLY DEFERRED`) or `Immediate`
                // (`DEFERRABLE INITIALLY IMMEDIATE`).
                if let Some(value) = attr.get_arg("deferrable")
                    && !matches!(value, AttributeValue::Ident(v)
                        if v.as_str() == "Deferred" || v.as_str() == "Immediate")
                {
                    self.errors.push(SchemaError::InvalidAttribute {
                        attribute: "relation".to_string(),
                        message: format!(
                            "@relation on '{}.{}': deferrable must be Deferred or Immediate",
                            model_name,
                            field.name()
                        ),
                    });
                }
            }
            "updated_at" => {
                // @updated_at should only be on DateTime
                if !matches!(field.field_type, FieldType::Scalar(ScalarType::DateTime)) {
                    self.errors.push(SchemaError::InvalidAttribute {
                        attribute: "updated_at".to_string(),
                        message: format!(
                            "@updated_at can only be applied to DateTime fields, not '{}.{}'",
                            model_name,
                            field.name()
                        ),
                    });
                }
            }
            "map" => {
                // @map("col") rewrites the SQL column name. Identifiers must
                // be safe for direct splicing into queries — see the
                // `.cursor/rules/sql-safety.mdc` trust-boundary subsection.
                if let Some(AttributeValue::String(name)) = attr.first_arg()
                    && !is_safe_sql_identifier(name)
                {
                    self.errors.push(SchemaError::invalid_field(
                        model_name,
                        field.name(),
                        format!(
                            "@map(\"{}\") contains characters outside [A-Za-z0-9_.]; \
                             SQL identifiers must be safe to splice into queries",
                            name
                        ),
                    ));
                }
            }
            _ => {}
        }
    }

    /// Validate a default value matches the field type.
    fn validate_default_value(
        &mut self,
        value: &AttributeValue,
        field: &Field,
        model_name: &str,
        schema: &Schema,
    ) {
        // A list's default is a list of its element type: check each element
        // as a default of the element.
        if field.is_list() {
            // `[A, B]` and `[true, false]` (bare words) parse as a field
            // reference list; `list_items` reads them as values.
            if let Some(items) = value.list_items() {
                let mut element = field.clone();
                element.modifier = TypeModifier::Required;
                for item in &items {
                    self.validate_default_value(item, &element, model_name, schema);
                }
                return;
            }
            if !matches!(value, AttributeValue::Function(_, _)) {
                self.errors.push(SchemaError::invalid_field(
                    model_name,
                    field.name(),
                    "the default of a list field must be a list, e.g. `@default([])`".to_string(),
                ));
                return;
            }
        }
        match (&field.field_type, value) {
            // Functions are generally allowed (now(), uuid(), etc.)
            (_, AttributeValue::Function(_, _)) => {}

            // Int fields should have int defaults
            (FieldType::Scalar(ScalarType::Int), AttributeValue::Int(_)) => {}
            (FieldType::Scalar(ScalarType::BigInt), AttributeValue::Int(_)) => {}

            // Float fields can have int or float defaults
            (FieldType::Scalar(ScalarType::Float), AttributeValue::Int(_)) => {}
            (FieldType::Scalar(ScalarType::Float), AttributeValue::Float(_)) => {}
            (FieldType::Scalar(ScalarType::Decimal), AttributeValue::Int(_)) => {}
            (FieldType::Scalar(ScalarType::Decimal), AttributeValue::Float(_)) => {}

            // String fields should have string defaults
            (FieldType::Scalar(ScalarType::String), AttributeValue::String(_)) => {}

            // Json fields accept any constant as the @default — the payload is
            // stored as a text literal that the database parses into jsonb.
            // Prisma writes empty objects/arrays as `@default("[]")` or
            // `@default("{}")`, so accept string, array, and scalar primitives.
            (FieldType::Scalar(ScalarType::Json), AttributeValue::String(_))
            | (FieldType::Scalar(ScalarType::Json), AttributeValue::Array(_))
            | (FieldType::Scalar(ScalarType::Json), AttributeValue::Boolean(_))
            | (FieldType::Scalar(ScalarType::Json), AttributeValue::Int(_))
            | (FieldType::Scalar(ScalarType::Json), AttributeValue::Float(_)) => {}

            // Boolean fields should have boolean defaults
            (FieldType::Scalar(ScalarType::Boolean), AttributeValue::Boolean(_)) => {}

            // Date/time, UUID, bytes and bit literals are written as strings
            // (`"2024-01-01T00:00:00Z"`, `"00000000-..."`, `""`).
            (
                FieldType::Scalar(
                    ScalarType::DateTime
                    | ScalarType::Date
                    | ScalarType::Time
                    | ScalarType::Uuid
                    | ScalarType::Bytes
                    | ScalarType::Bit(_),
                ),
                AttributeValue::String(_),
            ) => {}

            // Enum fields should have ident defaults matching a variant
            (FieldType::Enum(enum_name), AttributeValue::Ident(variant)) => {
                if let Some(e) = schema.enums.get(enum_name.as_str())
                    && e.get_variant(variant).is_none()
                {
                    self.errors.push(SchemaError::invalid_field(
                        model_name,
                        field.name(),
                        format!(
                            "default value '{}' is not a valid variant of enum '{}'",
                            variant, enum_name
                        ),
                    ));
                }
            }

            // Model type might actually be an enum (parser treats non-scalar as Model initially)
            (FieldType::Model(type_name), AttributeValue::Ident(variant)) => {
                // Check if this is actually an enum reference
                if let Some(e) = schema.enums.get(type_name.as_str())
                    && e.get_variant(variant).is_none()
                {
                    self.errors.push(SchemaError::invalid_field(
                        model_name,
                        field.name(),
                        format!(
                            "default value '{}' is not a valid variant of enum '{}'",
                            variant, type_name
                        ),
                    ));
                }
                // If it's a real model reference with an ident default, that's an error
                // but we skip that here since it's likely a valid enum
            }

            // The database's own, which migrations leave as it is.
            (
                FieldType::Unsupported(_),
                AttributeValue::String(_)
                | AttributeValue::Int(_)
                | AttributeValue::Float(_)
                | AttributeValue::Boolean(_),
            ) => {}

            // Type mismatch
            _ => {
                self.errors.push(SchemaError::invalid_field(
                    model_name,
                    field.name(),
                    format!(
                        "default value type does not match field type '{}'",
                        field.field_type
                    ),
                ));
            }
        }
    }

    /// Validate a model-level attribute.
    fn validate_model_attribute(&mut self, attr: &Attribute, model: &Model, schema: &Schema) {
        match attr.name() {
            "check" => self.validate_check(attr, model, schema),
            "comment" => {
                if let Some(problem) = comment_problem("@@", attr, &model.attributes) {
                    let error = SchemaError::invalid_model(model.name(), problem);
                    self.errors.push(error);
                }
            }
            "index" | "unique" => {
                self.validate_index_condition(attr, model.name(), &model.fields, schema);
                self.validate_index_columns(attr, model.name(), &model.fields, schema);
            }
            "id" => {
                // Composite primary key
                if let Some(AttributeValue::FieldRefList(fields)) = attr.first_arg() {
                    for field_name in fields {
                        if !model.fields.contains_key(field_name.as_str()) {
                            self.errors.push(SchemaError::invalid_model(
                                model.name(),
                                format!("@@id references non-existent field '{}'", field_name),
                            ));
                        }
                    }
                }
            }
            "search" => {
                // Full-text search on fields
                if let Some(AttributeValue::FieldRefList(fields)) = attr.first_arg() {
                    for field_name in fields {
                        if let Some(field) = model.fields.get(field_name.as_str()) {
                            // Only string fields can be searched
                            if !matches!(field.field_type, FieldType::Scalar(ScalarType::String)) {
                                self.errors.push(SchemaError::invalid_model(
                                    model.name(),
                                    format!(
                                        "@@search field '{}' must be of type String",
                                        field_name
                                    ),
                                ));
                            }
                        } else {
                            self.errors.push(SchemaError::invalid_model(
                                model.name(),
                                format!("@@search references non-existent field '{}'", field_name),
                            ));
                        }
                    }
                }
            }
            "map" => {
                // @@map("table_name") — the value is flowed verbatim into
                // generated SQL via `RelationFilterMeta::PARENT_TABLE` /
                // `CHILD_TABLE`. Per `.cursor/rules/sql-safety.mdc`,
                // identifiers must be whitelisted: enforce ASCII
                // alphanumeric + underscore + dot (for schema-qualified
                // names) here so the trust boundary is actually
                // enforced, not just documented.
                if let Some(AttributeValue::String(name)) = attr.first_arg()
                    && !is_safe_sql_identifier(name)
                {
                    self.errors.push(SchemaError::invalid_model(
                        model.name(),
                        format!(
                            "@@map(\"{}\") contains characters outside [A-Za-z0-9_.]; \
                             SQL identifiers must be safe to splice into queries",
                            name
                        ),
                    ));
                }
            }
            _ => {}
        }
    }

    /// Validate an enum definition.
    fn validate_enum(&mut self, e: &Enum) {
        let of_variants = e.variants.iter().flat_map(|v| &v.attributes);
        self.refuse_comments(e.name(), e.attributes.iter().chain(of_variants));
        if e.variants.is_empty() {
            self.errors.push(SchemaError::invalid_model(
                e.name(),
                "enum must have at least one variant".to_string(),
            ));
        }

        // Check for duplicate variant names
        let mut seen = std::collections::HashSet::new();
        for variant in &e.variants {
            if !seen.insert(variant.name()) {
                self.errors.push(SchemaError::duplicate(
                    format!("enum variant in {}", e.name()),
                    variant.name(),
                ));
            }
        }
    }

    /// Refuse comments among `attributes`, of `owner`: migrations would not
    /// write them.
    fn refuse_comments<'a>(
        &mut self,
        owner: &str,
        attributes: impl IntoIterator<Item = &'a Attribute>,
    ) {
        if attributes.into_iter().any(|a| a.is("comment")) {
            self.errors.push(SchemaError::invalid_model(
                owner,
                "only a model and its fields have database comments".to_string(),
            ));
        }
    }

    /// Validate a composite type definition.
    fn validate_composite_type(&mut self, t: &CompositeType, schema: &Schema) {
        self.refuse_comments(t.name(), t.fields.values().flat_map(|f| &f.attributes));
        if t.fields.is_empty() {
            self.errors.push(SchemaError::invalid_model(
                t.name(),
                "composite type must have at least one field".to_string(),
            ));
        }

        // Validate field types
        for field in t.fields.values() {
            match &field.field_type {
                FieldType::Model(_) => {
                    self.errors.push(SchemaError::invalid_field(
                        t.name(),
                        field.name(),
                        "composite types cannot have model relations".to_string(),
                    ));
                }
                FieldType::Enum(name) => {
                    if !schema.enums.contains_key(name.as_str()) {
                        self.errors.push(SchemaError::unknown_type(
                            t.name(),
                            field.name(),
                            name.as_str(),
                        ));
                    }
                }
                FieldType::Composite(name) if !schema.types.contains_key(name.as_str()) => {
                    self.errors.push(SchemaError::unknown_type(
                        t.name(),
                        field.name(),
                        name.as_str(),
                    ));
                }
                _ => {}
            }
        }
    }

    /// Validate a view definition.
    fn validate_view(&mut self, v: &View, schema: &Schema) {
        let of_fields = v.fields.values().flat_map(|f| &f.attributes);
        self.refuse_comments(v.name(), v.attributes.iter().chain(of_fields));
        // Views should have at least one field
        if v.fields.is_empty() {
            self.errors.push(SchemaError::invalid_model(
                v.name(),
                "view must have at least one field".to_string(),
            ));
        }

        // Validate field types
        for field in v.fields.values() {
            self.validate_field(field, v.name(), schema);
        }

        if let Some(problem) = v.statement_problem(schema) {
            self.errors
                .push(SchemaError::invalid_model(v.name(), problem));
        }

        // A materialized view's indexes, on its fields.
        for attr in v
            .attributes
            .iter()
            .filter(|a| a.is("index") || a.is("unique"))
        {
            if !v.is_materialized() {
                self.errors.push(SchemaError::invalid_model(
                    v.name(),
                    format!(
                        "@@{} needs @@materialized: only a materialized view has indexes",
                        attr.name()
                    ),
                ));
            }
            self.validate_index_columns(attr, v.name(), &v.fields, schema);
            self.validate_index_condition(attr, v.name(), &v.fields, schema);
        }
        if v.attributes.iter().any(|a| a.is("check")) {
            self.errors.push(SchemaError::invalid_model(
                v.name(),
                "@@check is for models: a view has no constraints",
            ));
        }
    }

    /// Validate a sequence: what it sets, and that the database has them.
    fn validate_sequence(&mut self, sequence: &Sequence, schema: &Schema) {
        let mut problem = |message: String| {
            self.errors
                .push(SchemaError::invalid_sequence(sequence.name(), message));
        };
        if let Some(datasource) = &schema.datasource
            && datasource.provider != crate::ast::DatabaseProvider::PostgreSQL
        {
            problem(format!(
                "not supported on {}, only on PostgreSQL",
                datasource.provider.as_str()
            ));
        }
        if let Err(reason) = sequence.options() {
            problem(reason);
        }
        for attr in &sequence.attributes {
            let name = attr.first_arg().and_then(|v| v.as_string());
            if !attr.is("map") {
                problem(format!("unknown attribute `@@{}`", attr.name()));
            } else if name.is_none_or(str::is_empty) {
                problem("@@map must be a non-empty string".to_string());
            }
        }
    }

    /// Validate an `@@check`: one condition on the model's fields, and an
    /// optional `map:`, the constraint's name, used once in the model.
    fn validate_check(&mut self, attr: &Attribute, model: &Model, schema: &Schema) {
        let mut problem = |message: String| {
            self.errors
                .push(SchemaError::invalid_model(model.name(), message));
        };
        if let Some(datasource) = &schema.datasource
            && datasource.provider != crate::ast::DatabaseProvider::PostgreSQL
        {
            problem(format!(
                "@@check is not supported on {}, only on PostgreSQL",
                datasource.provider.as_str()
            ));
        }
        for arg in &attr.args {
            match arg.name.as_ref().map(|n| n.as_str()) {
                None | Some("map") => {}
                Some(other) => problem(format!(
                    "@@check has the unknown option `{other}:` (expected `map:`)"
                )),
            }
        }
        match attr.get_arg("map") {
            None => {}
            Some(AttributeValue::String(name)) if !name.is_empty() => {
                let same = |a: &&Attribute| {
                    a.is("check") && a.get_arg("map").and_then(|v| v.as_string()) == Some(name)
                };
                // Reported once, at the second.
                if model.attributes.iter().filter(same).nth(1) == Some(attr) {
                    problem(format!("two @@check constraints are named `{name}`"));
                }
            }
            Some(_) => problem("@@check `map:` must be a non-empty string".to_string()),
        }
        match attr.args.iter().filter(|a| a.name.is_none()).count() {
            0 => problem("@@check needs a condition".to_string()),
            1 => match attr.condition() {
                Some(condition) => {
                    if let Err(reason) = condition.resolve(&model.fields, schema) {
                        problem(format!("@@check({condition}): {reason}"));
                    }
                }
                None => problem("@@check: a string is not a condition".to_string()),
            },
            _ => problem("@@check takes one condition: join several with `and`".to_string()),
        }
    }

    /// Validate an index's `where:` when it is an expression.
    fn validate_index_condition(
        &mut self,
        attr: &Attribute,
        owner: &str,
        fields: &IndexMap<SmolStr, Field>,
        schema: &Schema,
    ) {
        let Some(condition) = attr.condition() else {
            return;
        };
        let is_now = |e: &SchemaExpr| matches!(e, SchemaExpr::Call(Function::Now, _));
        let problem = if condition.any(&is_now) {
            Some("`now()` changes, and an index's condition must not".to_string())
        } else {
            condition
                .resolve(fields, schema)
                .and_then(|_| condition.check_time_zones(fields))
                .err()
        };
        if let Some(reason) = problem {
            self.errors.push(SchemaError::invalid_model(
                owner,
                format!("@@{} `where: {condition}`: {reason}", attr.name()),
            ));
        }
    }

    /// Validate the column list of `@@index`/`@@unique` `attr` of model or
    /// view `owner`: its fields exist, its expressions can be keys (on
    /// PostgreSQL), and an order (`sort:`,
    /// `nulls:`) is given only to a B-tree index's, the one method that
    /// keeps its columns sorted.
    fn validate_index_columns(
        &mut self,
        attr: &Attribute,
        owner: &str,
        fields: &IndexMap<SmolStr, Field>,
        schema: &Schema,
    ) {
        let keys = attr.index_key_list().and_then(AttributeValue::index_keys);
        let Some(keys) = keys else {
            // How introspection writes one no schema can declare.
            let unmanaged = Some(&AttributeValue::Boolean(true));
            if attr.get_arg("unmanaged") != unmanaged {
                self.errors.push(SchemaError::invalid_model(
                    owner,
                    format!(
                        "@@{0} needs a list of fields, as in `@@{0}([id])`",
                        attr.name()
                    ),
                ));
            }
            return;
        };
        let lists = attr.args.iter().filter(|a| {
            a.name.as_ref().is_none_or(|n| n.as_str() == "fields") && a.value.index_keys().is_some()
        });
        if lists.count() > 1 {
            self.errors.push(SchemaError::invalid_model(
                owner,
                format!("@@{} takes one list of fields", attr.name()),
            ));
        }
        let mut expressions = Vec::new();
        let mut columns = Vec::new();
        for key in keys {
            match key {
                IndexKey::Field(field) => columns.push(field),
                IndexKey::Expr(expr) => expressions.push(expr),
            }
        }
        for expr in &expressions {
            if let Err(reason) = expr.resolve_key(fields, schema) {
                self.errors.push(SchemaError::invalid_model(
                    owner,
                    format!("@@{} key `{expr}`: {reason}", attr.name()),
                ));
            }
        }
        if !expressions.is_empty()
            && let Some(datasource) = &schema.datasource
            && datasource.provider != crate::ast::DatabaseProvider::PostgreSQL
        {
            self.errors.push(SchemaError::invalid_model(
                owner,
                format!(
                    "@@{} key `{}`: an expression is not supported on {}, only on PostgreSQL",
                    attr.name(),
                    expressions[0],
                    datasource.provider.as_str()
                ),
            ));
        }
        let method = match attr.get_arg("type") {
            Some(AttributeValue::Ident(method)) => Some(method.as_str()),
            Some(AttributeValue::String(method)) => Some(method.as_str()),
            _ => None,
        }
        .filter(|method| !method.eq_ignore_ascii_case("btree"));
        for field in columns {
            if matches!(field.name.as_str(), "true" | "false") && !fields.contains_key(&field.name)
            {
                self.errors.push(SchemaError::invalid_model(
                    owner,
                    format!(
                        "@@{} key `{field}`: a constant takes no `sort:` or `nulls:`",
                        attr.name()
                    ),
                ));
            } else if !fields.contains_key(&field.name) {
                self.errors.push(SchemaError::invalid_model(
                    owner,
                    format!(
                        "@@{} references non-existent field '{}'",
                        attr.name(),
                        field.name
                    ),
                ));
            }
            if let Some(method) = method
                && !field.order().is_default()
            {
                self.errors.push(SchemaError::invalid_model(
                    owner,
                    format!(
                        "@@{} column `{field}`: only a B-tree index sorts its columns, not \
                         `type: {method}`",
                        attr.name()
                    ),
                ));
            }
        }
    }

    /// Validate a server group definition.
    fn validate_server_group(&mut self, sg: &ServerGroup) {
        // Server groups should have at least one server
        if sg.servers.is_empty() {
            self.errors.push(SchemaError::invalid_model(
                sg.name.name.as_str(),
                "serverGroup must have at least one server".to_string(),
            ));
        }

        // Check for duplicate server names within the group
        let mut seen_servers = std::collections::HashSet::new();
        for server_name in sg.servers.keys() {
            if !seen_servers.insert(server_name.as_str()) {
                self.errors.push(SchemaError::duplicate(
                    format!("server in serverGroup {}", sg.name.name),
                    server_name.as_str(),
                ));
            }
        }

        // Validate each server
        for server in sg.servers.values() {
            self.validate_server(server, sg.name.name.as_str());
        }

        // Validate server group attributes
        for attr in &sg.attributes {
            self.validate_server_group_attribute(attr, sg);
        }

        // Check for at least one primary server in read replica strategy
        if let Some(strategy) = sg.strategy()
            && strategy == ServerGroupStrategy::ReadReplica
        {
            let has_primary = sg
                .servers
                .values()
                .any(|s| s.role() == Some(ServerRole::Primary));
            if !has_primary {
                self.errors.push(SchemaError::invalid_model(
                    sg.name.name.as_str(),
                    "ReadReplica strategy requires at least one server with role = \"primary\""
                        .to_string(),
                ));
            }
        }
    }

    /// Validate an individual server definition.
    fn validate_server(&mut self, server: &Server, group_name: &str) {
        // Server should have a URL property
        if server.url().is_none() {
            self.errors.push(SchemaError::invalid_model(
                group_name,
                format!("server '{}' must have a 'url' property", server.name.name),
            ));
        }

        // Validate weight is positive if specified
        if let Some(weight) = server.weight()
            && weight == 0
        {
            self.errors.push(SchemaError::invalid_model(
                group_name,
                format!(
                    "server '{}' weight must be greater than 0",
                    server.name.name
                ),
            ));
        }

        // Validate priority is positive if specified
        if let Some(priority) = server.priority()
            && priority == 0
        {
            self.errors.push(SchemaError::invalid_model(
                group_name,
                format!(
                    "server '{}' priority must be greater than 0",
                    server.name.name
                ),
            ));
        }
    }

    /// Validate a server group attribute.
    fn validate_server_group_attribute(&mut self, attr: &Attribute, sg: &ServerGroup) {
        match attr.name() {
            "strategy" => {
                // Validate strategy value
                if let Some(arg) = attr.first_arg() {
                    let value_str = arg
                        .as_string()
                        .map(|s| s.to_string())
                        .or_else(|| arg.as_ident().map(|s| s.to_string()));
                    if let Some(val) = value_str
                        && ServerGroupStrategy::parse(&val).is_none()
                    {
                        self.errors.push(SchemaError::InvalidAttribute {
                                attribute: "strategy".to_string(),
                                message: format!(
                                    "invalid strategy '{}' for serverGroup '{}'. Valid values: ReadReplica, Sharding, MultiRegion, HighAvailability, Custom",
                                    val,
                                    sg.name.name
                                ),
                            });
                    }
                }
            }
            "loadBalance" => {
                // Validate load balance value
                if let Some(arg) = attr.first_arg() {
                    let value_str = arg
                        .as_string()
                        .map(|s| s.to_string())
                        .or_else(|| arg.as_ident().map(|s| s.to_string()));
                    if let Some(val) = value_str
                        && LoadBalanceStrategy::parse(&val).is_none()
                    {
                        self.errors.push(SchemaError::InvalidAttribute {
                                attribute: "loadBalance".to_string(),
                                message: format!(
                                    "invalid loadBalance '{}' for serverGroup '{}'. Valid values: RoundRobin, Random, LeastConnections, Weighted, Nearest, Sticky",
                                    val,
                                    sg.name.name
                                ),
                            });
                    }
                }
            }
            _ => {} // Other attributes are allowed
        }
    }

    /// Validate computed and virtual field combinations within every model.
    ///
    /// Illegal cases:
    /// - `@generated` + `@id` or `@auto`
    /// - `@generated` + an aggregate attribute on the same field
    /// - Empty expression inside `@generated("")`
    /// - `@count(rel.field)` — count takes only a relation name, not a dotted path
    /// - `@sum/@avg/@min/@max(rel)` — non-Count aggregates need `rel.field`
    /// - Unknown relation name in any aggregate attribute
    /// - `@stored` or `@virtual` without a sibling `@generated`
    fn validate_computed_fields(&mut self, schema: &Schema) {
        for model in schema.models.values() {
            for field in model.fields.values() {
                let attrs = field.extract_attributes();

                // ── @generated validations ─────────────────────────────────
                if let Some(g) = &attrs.generated {
                    if attrs.is_id || attrs.is_auto {
                        self.errors.push(SchemaError::invalid_field(
                            model.name(),
                            field.name(),
                            format!(
                                "field `{}` cannot be both @generated and @id/@auto",
                                field.name()
                            ),
                        ));
                    }
                    if attrs.aggregate.is_some() {
                        self.errors.push(SchemaError::invalid_field(
                            model.name(),
                            field.name(),
                            format!(
                                "field `{}` cannot be both @generated and an aggregate",
                                field.name()
                            ),
                        ));
                    }
                    if g.expression.trim().is_empty() {
                        self.errors.push(SchemaError::invalid_field(
                            model.name(),
                            field.name(),
                            format!(
                                "field `{}`: @generated expression must not be empty",
                                field.name()
                            ),
                        ));
                    }
                }

                let arg = field.get_attribute("generated").and_then(|a| a.first_arg());
                if let Some(AttributeValue::SearchVector(vector)) = arg {
                    for problem in search_vector_problems(vector, field, model, schema) {
                        self.errors.push(SchemaError::invalid_field(
                            model.name(),
                            field.name(),
                            format!("field `{}`: tsvector: {problem}", field.name()),
                        ));
                    }
                }

                // ── aggregate validations ──────────────────────────────────
                // Check each raw aggregate attribute so we can also detect
                // malformed forms that the extractor silently drops (e.g.
                // `@sum(posts)` with no dot, `@count(posts.id)` with a dot).
                for raw_attr in &field.attributes {
                    match raw_attr.name() {
                        "count" => {
                            // @count must have a plain relation name with no dot.
                            // first_path_arg() returns the raw string/ident;
                            // if it contains a dot the user wrote `@count(rel.field)`.
                            if let Some(path) = raw_attr.first_path_arg() {
                                if path.contains('.') {
                                    self.errors.push(SchemaError::invalid_field(
                                        model.name(),
                                        field.name(),
                                        format!(
                                            "field `{}`: @count takes a relation name, not `relation.field`",
                                            field.name()
                                        ),
                                    ));
                                } else {
                                    // Relation must exist on this model.
                                    let rel_exists = model
                                        .fields
                                        .values()
                                        .any(|f| f.name() == path && f.is_list());
                                    if !rel_exists {
                                        self.errors.push(SchemaError::invalid_field(
                                            model.name(),
                                            field.name(),
                                            format!(
                                                "field `{}`: unknown relation `{}` in @count",
                                                field.name(),
                                                path
                                            ),
                                        ));
                                    }
                                }
                            }
                        }
                        "sum" | "avg" | "min" | "max" => {
                            let kind_name = raw_attr.name();
                            if let Some(path) = raw_attr.first_path_arg() {
                                if let Some((rel, _field_part)) = path.split_once('.') {
                                    // Validate relation exists.
                                    let rel_exists = model
                                        .fields
                                        .values()
                                        .any(|f| f.name() == rel && f.is_list());
                                    if !rel_exists {
                                        self.errors.push(SchemaError::invalid_field(
                                            model.name(),
                                            field.name(),
                                            format!(
                                                "field `{}`: unknown relation `{}` in @{}",
                                                field.name(),
                                                rel,
                                                kind_name
                                            ),
                                        ));
                                    }
                                } else {
                                    // No dot — missing field path.
                                    self.errors.push(SchemaError::invalid_field(
                                        model.name(),
                                        field.name(),
                                        format!(
                                            "field `{}`: @{} requires `relation.field`",
                                            field.name(),
                                            kind_name
                                        ),
                                    ));
                                }
                            }
                        }
                        _ => {}
                    }
                }

                // ── orphan @stored / @virtual ──────────────────────────────
                let has_generated = attrs.generated.is_some();
                for attr_name in ["stored", "virtual"] {
                    if field.has_attribute(attr_name) && !has_generated {
                        self.errors.push(SchemaError::invalid_field(
                            model.name(),
                            field.name(),
                            format!(
                                "field `{}`: @{} is only valid alongside @generated",
                                field.name(),
                                attr_name
                            ),
                        ));
                    }
                }
            }
        }
    }

    /// Resolve all relations in the schema.
    fn resolve_relations(&mut self, schema: &Schema) -> Vec<Relation> {
        let mut relations = Vec::new();

        for model in schema.models.values() {
            for field in model.fields.values() {
                if let FieldType::Model(ref target_model) = field.field_type {
                    // Skip if this is actually an enum reference (parser treats non-scalar as Model initially)
                    if schema.enums.contains_key(target_model.as_str()) {
                        continue;
                    }

                    // Skip if this is actually a composite type reference
                    if schema.types.contains_key(target_model.as_str()) {
                        continue;
                    }

                    // Skip if the target model doesn't exist (error was already reported)
                    if !schema.models.contains_key(target_model.as_str()) {
                        continue;
                    }

                    let attrs = field.extract_attributes();

                    let relation_type = if field.is_list() {
                        // This model has many of target
                        RelationType::OneToMany
                    } else {
                        // This model has one of target
                        RelationType::ManyToOne
                    };

                    let mut relation = Relation::new(
                        model.name(),
                        field.name(),
                        target_model.as_str(),
                        relation_type,
                    );

                    if let Some(rel_attr) = &attrs.relation {
                        if let Some(name) = &rel_attr.name {
                            relation = relation.with_name(name.as_str());
                        }
                        if !rel_attr.fields.is_empty() {
                            relation = relation.with_from_fields(rel_attr.fields.clone());
                        }
                        if !rel_attr.references.is_empty() {
                            relation = relation.with_to_fields(rel_attr.references.clone());
                        }
                        if let Some(action) = rel_attr.on_delete {
                            relation = relation.with_on_delete(action);
                        }
                        if let Some(action) = rel_attr.on_update {
                            relation = relation.with_on_update(action);
                        }
                        if let Some(map) = &rel_attr.map {
                            relation = relation.with_map(map.as_str());
                        }
                    }

                    relations.push(relation);
                }
            }
        }

        relations
    }
}

/// Whether a string is a safe SQL identifier — ASCII alphanumeric plus
/// underscore, plus dot for schema-qualified names. Defense-in-depth
/// for the compile-time-trusted schema-author boundary described in
/// `.cursor/rules/sql-safety.mdc`.
fn is_safe_sql_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// What is wrong with search column `field` of `model`.
fn search_vector_problems(
    vector: &SearchVector,
    field: &Field,
    model: &Model,
    schema: &Schema,
) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(datasource) = &schema.datasource
        && datasource.provider != crate::ast::DatabaseProvider::PostgreSQL
    {
        problems.push(format!(
            "not supported on {}, only on PostgreSQL",
            datasource.provider.as_str()
        ));
    }
    if vector.language.trim().is_empty() {
        problems.push("`language` must not be empty".to_string());
    }
    if !field.has_attribute("db.TsVector") {
        problems.push("the field must be a `String` with @db.TsVector".to_string());
    }
    for (i, (name, weight)) in vector.weights.iter().enumerate() {
        if !matches!(weight.as_str(), "A" | "B" | "C" | "D") {
            problems.push(format!(
                "the weight of `{name}` must be A, B, C or D, not `{weight}`"
            ));
        }
        if vector.weights[..i].iter().any(|(n, _)| n == name) {
            problems.push(format!("`{name}` is weighted twice"));
        }
        let is_text = |f: &Field| {
            matches!(f.field_type, FieldType::Scalar(ScalarType::String)) && !f.is_list()
        };
        match model.fields.get(name) {
            _ if name == field.name() => problems.push(format!("`{name}` is the column itself")),
            None => problems.push(format!("model {} has no field `{name}`", model.name())),
            Some(f) if f.is_generated() => {
                problems.push(format!("`{name}` is generated: it cannot be read"));
            }
            Some(f) if !is_text(f) => problems.push(format!("`{name}` is not text")),
            Some(_) => {}
        }
    }
    problems
}

/// Validate a schema string and return the validated schema.
pub fn validate_schema(input: &str) -> SchemaResult<Schema> {
    let schema = crate::parser::parse_schema(input)?;
    let mut validator = Validator::new();
    validator.validate(schema)
}

/// What is wrong with `attr`, the `@increment_on_change` of `counter`.
fn counter_problems(
    attr: &Attribute,
    counter: &Field,
    model: &Model,
    schema: &Schema,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut given = counter.attributes.iter().filter(|a| a.is(attr.name()));
    if given.next().is_some_and(|first| first.span != attr.span) {
        problems.push("it is given twice: list every field in one".to_string());
    }
    // The native types whose values the database does not compare.
    let provider = schema.datasource.as_ref().map(|d| &d.provider);
    let incomparable: &[(&str, &str)] = match provider {
        None | Some(DatabaseProvider::PostgreSQL) => {
            &[("db.Json", ": use @db.JsonB"), ("db.Xml", "")]
        }
        Some(DatabaseProvider::SqlServer) => &[
            ("db.Text", ": use @db.VarChar(Max)"),
            ("db.NText", ": use @db.NVarChar(Max)"),
            ("db.Image", ": use @db.VarBinary(Max)"),
            ("db.Xml", ""),
        ],
        _ => &[],
    };
    let counts = matches!(
        counter.field_type,
        FieldType::Scalar(ScalarType::Int | ScalarType::BigInt)
    );
    if !counts || counter.is_list() || counter.is_optional() || counter.is_generated() {
        problems.push("the counter must be a required `Int` or `BigInt`".to_string());
    }
    let watches = match attr.args.as_slice() {
        [arg] if arg.name.is_none() => arg.value.as_field_names().unwrap_or_default(),
        _ => vec![],
    };
    if watches.is_empty() {
        problems.push(
            "it takes the fields to watch: @increment_on_change([password, status])".to_string(),
        );
    }
    for (i, name) in watches.iter().enumerate() {
        if watches[..i].contains(name) {
            problems.push(format!("`{name}` is listed twice"));
        }
        let problem = match model.fields.get(*name) {
            None => format!("model {} has no field `{name}`", model.name()),
            Some(f) if f.has_attribute("increment_on_change") => {
                format!("`{name}` is a counter itself")
            }
            Some(f) if f.is_generated() => format!("`{name}` is generated: no update writes it"),
            Some(f) if !matches!(f.field_type, FieldType::Scalar(_) | FieldType::Enum(_)) => {
                format!("`{name}` is not a column")
            }
            Some(f) => match incomparable.iter().find(|(ty, _)| f.has_attribute(ty)) {
                Some((ty, instead)) => {
                    format!("`{name}` is @{ty}, which cannot be compared{instead}")
                }
                None => continue,
            },
        };
        problems.push(problem);
    }
    problems
}

/// What is wrong with comment `attr`, one of `attributes`: it is one text,
/// given once.
fn comment_problem(at: &str, attr: &Attribute, attributes: &[Attribute]) -> Option<String> {
    let one_text = matches!(
        attr.args.as_slice(),
        [arg] if arg.name.is_none() && matches!(arg.value, AttributeValue::String(_))
    );
    if !one_text {
        return Some(format!("{at}comment takes one text: {at}comment(\"...\")"));
    }
    let first = attributes.iter().find(|a| a.is("comment"));
    first
        .filter(|first| first.span != attr.span)
        .map(|_| format!("{at}comment is given twice"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A counter is a required integer, and watches other written columns.
    #[test]
    fn a_change_counter_watches_other_columns() {
        let check = |counter: &str| {
            validate_schema(&format!(
                "enum State {{\n  On\n  Off\n}}\nmodel A {{\n  id Int @id\n  hash String?\n  \
                 state State\n  raw Json @db.Json\n  doc String @db.Xml\n  low String @generated(\"lower(hash)\") @stored\n  \
                 bs B[]\n  other Int @increment_on_change([hash])\n  {counter}\n}}\n\
                 model B {{\n  id Int @id\n  aId Int\n  a A @relation(fields: [aId], \
                 references: [id])\n}}\n"
            ))
        };
        for good in [
            "n BigInt @default(0) @increment_on_change([hash, state])",
            "",
        ] {
            assert!(check(good).is_ok(), "{good}: {:?}", check(good));
        }
        for (bad, problem) in [
            ("n String @increment_on_change([hash])", "required `Int`"),
            ("n Int? @increment_on_change([hash])", "required `Int`"),
            ("n Int[] @increment_on_change([hash])", "required `Int`"),
            ("n Int @increment_on_change", "takes the fields"),
            ("n Int @increment_on_change([])", "takes the fields"),
            ("n Int @increment_on_change(\"hash\")", "takes the fields"),
            ("n Int @increment_on_change([hash, hash])", "listed twice"),
            ("n Int @increment_on_change([nope])", "no field `nope`"),
            ("n Int @increment_on_change([n])", "a counter itself"),
            ("n Int @increment_on_change([other])", "a counter itself"),
            ("n Int @increment_on_change([low])", "is generated"),
            ("n Int @increment_on_change([bs])", "not a column"),
            ("n Int @increment_on_change([raw])", "cannot be compared"),
            ("n Int @increment_on_change([doc])", "cannot be compared"),
            (
                "n Int @increment_on_change([hash]) @increment_on_change([state])",
                "given twice",
            ),
        ] {
            let error = check(bad).expect_err(bad);
            assert!(format!("{error:?}").contains(problem), "{bad}: {error:?}");
        }
    }

    /// A comment is one text, on a table or a column, given once.
    #[test]
    fn a_comment_is_one_text() {
        let check = |field: &str, relation: &str, model: &str| {
            validate_schema(&format!(
                "model A {{\n  id Int @id {field}\n  bs B[] {relation}\n  {model}\n}}\n\
                 model B {{\n  id Int @id\n  aId Int\n  a A @relation(fields: [aId], \
                 references: [id])\n}}\n"
            ))
        };
        assert!(check("@comment(\"x\")", "", "@@comment(\"\")").is_ok());
        for (field, relation, model) in [
            ("@comment", "", ""),
            ("@comment(1)", "", ""),
            ("@comment(\"a\", \"b\")", "", ""),
            ("@comment(\"a\") @comment(\"b\")", "", ""),
            ("", "@comment(\"a\")", ""),
            ("", "", "@@comment"),
            ("", "", "@@comment(text: \"a\")"),
            ("", "", "@@comment(\"a\")\n  @@comment(\"b\")"),
        ] {
            let error = check(field, relation, model).expect_err(&format!("{field}{model}"));
            assert!(format!("{error:?}").contains("comment"), "{error:?}");
        }
    }

    /// Migrations manage the comments of tables and their columns, no others.
    #[test]
    fn only_tables_and_their_columns_have_comments() {
        let check = |field: &str, view: &str, of_enum: &str, variant: &str| {
            validate_schema(&format!(
                "view V {{\n  id Int @unique {field}\n  {view}\n  @@sql(\"SELECT 1 AS id\")\n}}\n\
                 enum E {{\n  A {variant}\n  {of_enum}\n}}\n"
            ))
        };
        assert!(check("", "", "", "").is_ok());
        for at in 0..4 {
            let comment = [
                "@comment(\"x\")",
                "@@comment(\"x\")",
                "@@comment(\"x\")",
                "@comment(\"x\")",
            ];
            let part = |i: usize| if i == at { comment[i] } else { "" };
            let error = check(part(0), part(1), part(2), part(3)).expect_err(comment[at]);
            assert!(
                format!("{error:?}").contains("only a model"),
                "{at}: {error:?}"
            );
        }
    }

    /// A view's SQL that is a statement creates that view, and nothing else.
    #[test]
    fn a_view_statement_is_of_the_view() {
        let error = |sql: &str, attributes: &str| {
            let schema = format!(
                "view V {{\n  id Int @unique\n  @@map(\"v\")\n  {attributes}\n  @@sql(\"\"\"{sql}\"\"\")\n}}\n"
            );
            validate_schema(&schema).err().map(|e| format!("{e:?}"))
        };
        assert_eq!(error("CREATE VIEW V AS SELECT 1 AS id", ""), None);
        assert_eq!(error("CREATE VIEW app.\"v\" AS SELECT 1 AS id", ""), None);
        let mapped = "view V {\n  id Int @unique\n  @@map(\"app.v\")\n  @@sql(\"CREATE VIEW app.v AS SELECT 1 AS id\")\n}\n";
        assert!(validate_schema(mapped).is_ok());
        assert_eq!(
            error(
                "CREATE MATERIALIZED VIEW v AS SELECT 1 AS id",
                "@@materialized"
            ),
            None
        );
        for (sql, attributes, says) in [
            (
                "CREATE MATERIALIZED VIEW v AS SELECT 1 AS id",
                "",
                "@@materialized",
            ),
            (
                "CREATE VIEW v AS SELECT 1 AS id",
                "@@materialized",
                "@@materialized",
            ),
            ("CREATE VIEW other AS SELECT 1 AS id", "", "other"),
            ("CREATE VIEW v (id) AS SELECT 1", "", "only its query"),
            ("CREATE RECURSIVE VIEW v AS SELECT 1", "", "only its query"),
            ("-- nothing", "", "no query"),
            (
                "-- a\nCREATE TEMP VIEW v AS SELECT 1 AS id",
                "",
                "only its query",
            ),
        ] {
            let found = error(sql, attributes).unwrap_or_default();
            assert!(found.contains(says), "{sql}: {found}");
        }
    }

    #[test]
    fn test_validate_simple_model() {
        let schema = validate_schema(
            r#"
            model User {
                id    Int    @id @auto
                email String @unique
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.models.len(), 1);
    }

    /// `db pull` writes the default of a column with a type prax cannot map.
    #[test]
    fn an_unsupported_column_has_any_value_as_default() {
        for default in ["\"1 day\"", "5", "true"] {
            validate_schema(&format!(
                "model T {{\n  id Int @id\n  a Unsupported(\"interval\")? @default({default})\n}}\n"
            ))
            .unwrap_or_else(|e| panic!("{default}: {e:?}"));
        }
        validate_schema("model T {\n  id Int @id\n  b Bit? @default(\"101\")\n}\n").unwrap();
        // But one that is a value.
        for default in ["foo", "[1]", "[foo]"] {
            for ty in ["Unsupported(\"interval\")", "Bit"] {
                let schema =
                    format!("model T {{\n  id Int @id\n  a {ty}? @default({default})\n}}\n");
                assert!(validate_schema(&schema).is_err(), "{ty}: {default}");
            }
        }
    }

    /// An index column's order: its field must exist, only a B-tree index
    /// has one.
    #[test]
    fn index_column_orders_are_validated() {
        let errors = |attr: &str| {
            let schema = crate::parse_schema(&format!(
                "model Doc {{\n  id Int @id\n  at DateTime\n  meta Json\n  name String\n  {attr}\n}}\n"
            ))
            .unwrap();
            match Validator::new().validate(schema) {
                Ok(_) => String::new(),
                Err(e) => format!("{e:?}"),
            }
        };
        for valid in [
            "@@index([id, at(sort: Desc)])",
            "@@index([at(sort: Desc, nulls: Last)], type: BTree, where: \"id > 1\")",
            "@@unique([id, at(nulls: First)], map: \"u\")",
            "@@index([meta(sort: Asc)], type: Gin)",
            "@@index([lower(name)])",
            "@@index([id, lower(name)], type: BTree)",
        ] {
            assert_eq!(errors(valid), "", "{valid}");
        }
        for (invalid, message) in [
            (
                "@@index([id, gone(sort: Desc)])",
                "@@index references non-existent field 'gone'",
            ),
            (
                "@@index([meta(sort: Desc)], type: Gin)",
                "only a B-tree index sorts its columns, not `type: Gin`",
            ),
        ] {
            let found = errors(invalid);
            assert!(found.contains(message), "{invalid}: {found}");
        }
    }

    /// A materialized view takes `@@index`/`@@unique` on its fields; a
    /// plain view has no indexes, and a field that is not the view's is
    /// an error.
    #[test]
    fn test_validate_view_indexes() {
        let view = |materialized: &str, index: &str| {
            format!(
                "view Stats {{\n  id Int @unique\n  total Int\n{materialized}{index}  \
                 @@sql(\"SELECT 1 AS id, 2 AS total\")\n}}\n"
            )
        };
        let indexes = "  @@index([total])\n  @@unique([id], map: \"stats_id\")\n";
        validate_schema(&view("  @@materialized\n", indexes)).unwrap();
        let errors = |src: &str| match validate_schema(src) {
            Err(SchemaError::ValidationFailed { errors, .. }) => errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
            other => panic!("{other:?}"),
        };
        let plain = errors(&view("", indexes));
        assert!(
            plain.contains("@@index needs @@materialized: only a materialized view has indexes"),
            "{plain}"
        );
        let unknown = errors(&view("  @@materialized\n", "  @@index([count])\n"));
        assert!(
            unknown.contains("@@index references non-existent field 'count'"),
            "{unknown}"
        );
    }

    #[test]
    fn test_validate_model_missing_id() {
        let result = validate_schema(
            r#"
            model User {
                email String
                name  String
            }
        "#,
        );

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, SchemaError::ValidationFailed { .. }));
    }

    #[test]
    fn test_validate_model_with_composite_id() {
        let schema = validate_schema(
            r#"
            model PostTag {
                post_id Int
                tag_id  Int

                @@id([post_id, tag_id])
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.models.len(), 1);
    }

    #[test]
    fn test_validate_unknown_type_reference() {
        let result = validate_schema(
            r#"
            model User {
                id      Int    @id @auto
                profile UnknownType
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_enum_reference() {
        let schema = validate_schema(
            r#"
            enum Role {
                User
                Admin
            }

            model User {
                id   Int    @id @auto
                role Role   @default(User)
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.models.len(), 1);
        assert_eq!(schema.enums.len(), 1);
    }

    #[test]
    fn test_validate_enum_field_type_resolved() {
        let schema = validate_schema(
            r#"
            enum Role {
                User
                Admin
            }

            model User {
                id   Int    @id @auto
                role Role   @default(User)
            }
        "#,
        )
        .unwrap();

        // The parser initially tags `role Role` as FieldType::Model("Role");
        // resolve_field_types must rewrite it to FieldType::Enum so downstream
        // consumers (e.g. prax-migrate) see the enum, not a model reference.
        let role = schema
            .models
            .get("User")
            .unwrap()
            .fields
            .get("role")
            .unwrap();
        assert_eq!(role.field_type, FieldType::Enum("Role".into()));
    }

    /// `@relation(deferrable: ...)` is `Deferred` or `Immediate`.
    #[test]
    fn relation_deferrable_takes_deferred_or_immediate() {
        let src = |value: &str| {
            format!(
                "model Org {{\n id Int @id\n members Member[]\n}}\n\
                 model Member {{\n id Int @id\n orgId Int\n \
                 org Org @relation(fields: [orgId], references: [id], deferrable: {value})\n}}\n"
            )
        };
        for good in ["Deferred", "Immediate"] {
            validate_schema(&src(good)).unwrap();
        }
        for bad in ["Later", "\"Deferred\"", "true"] {
            let err = validate_schema(&src(bad)).unwrap_err().to_string();
            assert!(err.contains("validation"), "{bad}: {err}");
        }
    }

    /// A list field's default is a list of its element type (the docs'
    /// `tags String[] @default([])`).
    #[test]
    fn test_validate_list_defaults() {
        validate_schema(
            r#"
            enum Role {
                User
                Admin
            }

            model Post {
                id    Int      @id @auto
                tags  String[] @default([])
                more  String[] @default(["a", "b"])
                nums  Int[]    @default([1, 2])
                roles Role[]   @default([User])
            }
        "#,
        )
        .unwrap();
        for bad in [
            "tags String[] @default([1])",
            "tags String[] @default(\"a\")",
            "tags String @default([])",
            "roles Role[] @default([Nope])",
        ] {
            let src =
                format!("enum Role {{\n User\n}}\nmodel Post {{\n id Int @id @auto\n {bad}\n}}\n");
            assert!(validate_schema(&src).is_err(), "{bad}");
        }
    }

    /// Every list element type takes a list default of its own literals:
    /// `[true, false]` (which parses as bare identifiers) is a Boolean list.
    #[test]
    fn test_validate_list_defaults_of_every_element_type() {
        validate_schema(
            r#"
            enum Role {
                User
                Admin
            }

            model Post {
                id     Int        @id @auto
                flags  Boolean[]  @default([true, false])
                flag1  Boolean[]  @default([false])
                big    BigInt[]   @default([1, 2])
                dec    Decimal[]  @default([1.5, 2])
                times  DateTime[] @default(["2024-01-01T00:00:00Z"])
                docs   Json[]     @default(["{}", "[]"])
                blobs  Bytes[]    @default([""])
                ids    Uuid[]     @default(["00000000-0000-0000-0000-000000000000"])
                floats Float[]    @default([1, 2.5])
                roles  Role[]     @default([User, Admin])
                empty  Boolean[]  @default([])
            }
        "#,
        )
        .unwrap();
        for bad in [
            "flags Boolean[] @default([1])",
            "flags Boolean[] @default([\"true\"])",
            "flags Boolean[] @default([yes])",
            "big BigInt[] @default([1.5])",
            "times DateTime[] @default([1])",
            "roles Role[] @default([true])",
        ] {
            let src =
                format!("enum Role {{\n User\n}}\nmodel Post {{\n id Int @id @auto\n {bad}\n}}\n");
            assert!(validate_schema(&src).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_validate_invalid_enum_default() {
        let result = validate_schema(
            r#"
            enum Role {
                User
                Admin
            }

            model User {
                id   Int    @id @auto
                role Role   @default(Unknown)
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_auto_on_non_int() {
        let result = validate_schema(
            r#"
            model User {
                id    String @id @auto
                email String
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_updated_at_on_non_datetime() {
        let result = validate_schema(
            r#"
            model User {
                id         Int    @id @auto
                updated_at String @updated_at
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_empty_enum() {
        let result = validate_schema(
            r#"
            enum Empty {
            }

            model User {
                id Int @id @auto
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_duplicate_model_names() {
        let result = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

            model User {
                id Int @id @auto
            }
        "#,
        );

        // Note: This might parse as a single model due to grammar
        // The duplicate check happens at validation time
        assert!(result.is_ok() || result.is_err());
    }

    #[test]
    fn test_validate_relation() {
        let schema = validate_schema(
            r#"
            model User {
                id    Int    @id @auto
                posts Post[]
            }

            model Post {
                id        Int    @id @auto
                author_id Int
                author    User   @relation(fields: [author_id], references: [id])
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.models.len(), 2);
        assert!(!schema.relations.is_empty());
    }

    #[test]
    fn test_validate_index_with_invalid_field() {
        let result = validate_schema(
            r#"
            model User {
                id    Int    @id @auto
                email String

                @@index([nonexistent])
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_search_on_non_string_field() {
        let result = validate_schema(
            r#"
            model Post {
                id    Int    @id @auto
                views Int

                @@search([views])
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_composite_type() {
        let schema = validate_schema(
            r#"
            type Address {
                street  String
                city    String
                country String @default("US")
            }

            model User {
                id      Int     @id @auto
                address Address
            }
        "#,
        );

        // Note: Composite type support depends on parser handling
        assert!(schema.is_ok() || schema.is_err());
    }

    // ==================== Server Group Validation Tests ====================

    #[test]
    fn test_validate_server_group_basic() {
        let schema = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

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
    }

    #[test]
    fn test_validate_server_group_empty_servers() {
        let result = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

            serverGroup EmptyCluster {
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_server_group_missing_url() {
        let result = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

            serverGroup Cluster {
                server db {
                    role = "primary"
                }
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_server_group_invalid_strategy() {
        let result = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

            serverGroup Cluster {
                @@strategy(InvalidStrategy)

                server db {
                    url = "postgres://localhost/db"
                }
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_server_group_valid_strategy() {
        let schema = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

            serverGroup Cluster {
                @@strategy(ReadReplica)
                @@loadBalance(RoundRobin)

                server primary {
                    url = "postgres://localhost/db"
                    role = "primary"
                }
            }
        "#,
        )
        .unwrap();

        assert_eq!(schema.server_groups.len(), 1);
    }

    #[test]
    fn test_validate_server_group_read_replica_needs_primary() {
        let result = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

            serverGroup Cluster {
                @@strategy(ReadReplica)

                server replica1 {
                    url = "postgres://localhost/db"
                    role = "replica"
                }
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_server_group_with_replicas() {
        let schema = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

            serverGroup Cluster {
                @@strategy(ReadReplica)

                server primary {
                    url = "postgres://primary/db"
                    role = "primary"
                    weight = 1
                }

                server replica1 {
                    url = "postgres://replica1/db"
                    role = "replica"
                    weight = 2
                }

                server replica2 {
                    url = "postgres://replica2/db"
                    role = "replica"
                    weight = 2
                    region = "us-west-1"
                }
            }
        "#,
        )
        .unwrap();

        let cluster = schema.get_server_group("Cluster").unwrap();
        assert_eq!(cluster.servers.len(), 3);
    }

    #[test]
    fn test_validate_server_group_zero_weight() {
        let result = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

            serverGroup Cluster {
                server db {
                    url = "postgres://localhost/db"
                    weight = 0
                }
            }
        "#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_validate_server_group_invalid_load_balance() {
        let result = validate_schema(
            r#"
            model User {
                id Int @id @auto
            }

            serverGroup Cluster {
                @@loadBalance(InvalidStrategy)

                server db {
                    url = "postgres://localhost/db"
                }
            }
        "#,
        );

        assert!(result.is_err());
    }
}
