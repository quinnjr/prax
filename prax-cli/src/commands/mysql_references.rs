//! Relations MySQL 8.4 refuses and MariaDB accepts.

use prax_migrate::SqlBackend;
use prax_schema::ast::{DatabaseProvider, FieldType, Model, Schema};

/// Every relation of a MySQL `schema` whose `references:` is indexed but is
/// neither the primary key nor a unique key of its model, as a warning.
///
/// MySQL 8.4 refuses such a foreign key by default
/// (`restrict_fk_on_non_standard_key`, error 6125); older MySQL and MariaDB
/// accept it. It is a warning, not an error, because prax cannot tell them
/// apart when a MariaDB project uses `provider = "mysql"`. One that says
/// `mariadb`, in the schema's `datasource` or in `prax.toml` (given as
/// `project_provider`), is not warned about.
///
/// References no index covers are errors:
/// [`prax_migrate::relation_reference_problems`].
pub(crate) fn non_unique_reference_warnings(
    schema: &Schema,
    project_provider: Option<&str>,
) -> Vec<String> {
    let mysql_schema = schema
        .datasource
        .as_ref()
        .is_some_and(|d| d.provider == DatabaseProvider::MySQL);
    let other_project = project_provider.is_some_and(|provider| {
        provider.eq_ignore_ascii_case("mariadb")
            || super::migrate::sql_backend_for_provider(provider)
                .is_ok_and(|backend| backend != SqlBackend::MySql)
    });
    if !mysql_schema || other_project {
        return Vec::new();
    }

    let mut models: Vec<&Model> = schema.models.values().collect();
    models.sort_by_key(|m| m.name());
    let mut warnings = Vec::new();
    for model in models {
        for field in model.fields.values().filter(|f| f.is_relation()) {
            let Some(relation) = field.extract_attributes().relation else {
                continue;
            };
            let FieldType::Model(target) = &field.field_type else {
                continue;
            };
            let Some(target) = schema.models.get(target.as_str()) else {
                continue;
            };
            let references: Vec<&str> = relation.references.iter().map(|r| r.as_str()).collect();
            if relation.fields.is_empty() || references.is_empty() {
                continue;
            }
            let indexes = indexes(target);
            let is_key = indexes
                .iter()
                .any(|(names, unique)| *unique && *names == references);
            let is_indexed = indexes
                .iter()
                .any(|(names, _)| names.starts_with(&references));
            if is_key || !is_indexed {
                continue;
            }
            let columns = references.join(", ");
            warnings.push(format!(
                "relation {}.{} references {}, which is indexed but not unique: MySQL 8.4 \
                 refuses the foreign key by default (error 6125; MariaDB and older MySQL \
                 accept it); add `@@unique([{columns}])` to {}, or reference its primary key",
                model.name(),
                field.name(),
                references
                    .iter()
                    .map(|r| format!("{}.{r}", target.name()))
                    .collect::<Vec<_>>()
                    .join(", "),
                target.name(),
            ));
        }
    }
    warnings
}

/// The indexes of `model`, each as its field names in order and whether it
/// is a key: the primary key, or a unique one without `where:`.
fn indexes(model: &Model) -> Vec<(Vec<&str>, bool)> {
    let columns = |attribute: &str| {
        model
            .fields
            .values()
            .filter(|f| !f.is_relation() && f.has_attribute(attribute))
            .map(|f| f.name())
            .collect::<Vec<_>>()
    };
    let mut indexes = vec![(columns("id"), true)];
    indexes.extend(columns("unique").into_iter().map(|name| (vec![name], true)));
    for attr in &model.attributes {
        if !(attr.is("id") || attr.is("unique") || attr.is("index")) {
            continue;
        }
        if let Some(names) = attr
            .get_arg("fields")
            .or_else(|| attr.first_arg())
            .and_then(|v| v.as_field_names())
        {
            let key = !attr.is("index") && attr.get_arg("where").is_none();
            indexes.push((names, key));
        }
    }
    indexes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Member.org` references `references` of `Org`, which has `attrs`.
    fn schema(provider: &str, attrs: &str, references: &str) -> Schema {
        let fields = references.replace("slug", "orgSlug").replace("id", "orgId");
        prax_schema::parse_schema(&format!(
            "datasource db {{\n  provider = \"{provider}\"\n  url = \"x://y\"\n}}\n\
             model Org {{\n  id Int @id\n  slug String\n  members Member[]\n{attrs}}}\n\
             model Member {{\n  id Int @id\n  orgId Int\n  orgSlug String\n  \
             org Org @relation(fields: [{fields}], references: [{references}])\n}}\n"
        ))
        .unwrap()
    }

    fn warnings(
        provider: &str,
        attrs: &str,
        references: &str,
        project: Option<&str>,
    ) -> Vec<String> {
        non_unique_reference_warnings(&schema(provider, attrs, references), project)
    }

    #[test]
    fn a_mysql_reference_to_a_non_unique_index_is_warned_about() {
        for attrs in [
            "  @@index([slug])\n",
            "  @@index([slug, id])\n",
            // The first column of a composite key is not a key.
            "  @@unique([slug, id])\n",
        ] {
            for project in [None, Some("mysql")] {
                let found = warnings("mysql", attrs, "slug", project);
                assert_eq!(found.len(), 1, "{attrs}: {found:?}");
                assert!(found[0].contains("Member.org"), "{found:?}");
                assert!(found[0].contains("add `@@unique([slug])` to Org"));
            }
        }
        let found = warnings("mysql", "  @@index([slug, id])\n", "slug, id", None);
        assert!(found[0].contains("add `@@unique([slug, id])` to Org"));
    }

    #[test]
    fn a_key_or_another_database_is_not_warned_about() {
        let unique = "  @@index([slug])\n  @@unique([slug])\n";
        assert!(warnings("mysql", unique, "slug", None).is_empty());
        assert!(warnings("mysql", "", "id", None).is_empty());
        let composite = "  @@unique([slug, id])\n";
        assert!(warnings("mysql", composite, "slug, id", None).is_empty());
        // No index at all is an error, not a warning.
        assert!(warnings("mysql", "", "slug", None).is_empty());

        let index = "  @@index([slug])\n";
        for project in ["mariadb", "MariaDB", "postgresql"] {
            assert!(warnings("mysql", index, "slug", Some(project)).is_empty());
        }
        assert!(warnings("postgresql", index, "slug", None).is_empty());
        for project in [None, Some("mysql"), Some("mariadb")] {
            assert!(warnings("mariadb", index, "slug", project).is_empty());
        }
        // Nor is it the error it is on PostgreSQL.
        let problems =
            |provider| prax_migrate::relation_reference_problems(&schema(provider, index, "slug"));
        assert!(problems("mariadb").is_empty(), "{:?}", problems("mariadb"));
        assert_eq!(problems("postgresql").len(), 1);
    }
}
