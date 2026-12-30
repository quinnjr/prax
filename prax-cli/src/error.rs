//! CLI error types and result alias.

use miette::Diagnostic;
use thiserror::Error;

/// Result type alias for CLI operations
pub type CliResult<T> = Result<T, CliError>;

/// CLI error types
#[derive(Error, Debug, Diagnostic)]
pub enum CliError {
    /// IO error
    #[error("IO error: {0}")]
    #[diagnostic(code(prax::io))]
    Io(#[from] std::io::Error),

    /// Configuration error
    #[error("Configuration error: {0}")]
    #[diagnostic(code(prax::config))]
    Config(String),

    /// Schema parsing error
    #[error("Schema error: {0}")]
    #[diagnostic(code(prax::schema))]
    Schema(String),

    /// Validation error
    #[error("Validation error: {0}")]
    #[diagnostic(code(prax::validation))]
    Validation(String),

    /// Migration error
    #[error("Migration error: {0}")]
    #[diagnostic(code(prax::migration))]
    Migration(String),

    /// Database error
    #[error("Database error: {0}")]
    #[diagnostic(code(prax::database))]
    Database(String),

    /// No connection could be established and no server answered (host
    /// down, refused, timeout, DNS, TLS handshake). Distinct from
    /// [`CliError::Database`] (a server answered: it refused the connection
    /// with a SQLSTATE, such as a wrong password or a missing database, or a
    /// query failed) so callers such as `migrate dev` can treat "no database
    /// reachable" as a greenfield source while still surfacing the server's
    /// refusals. Worded like `MigrationError::ConnectionFailed`.
    #[error("Could not connect to the database: {0}")]
    #[diagnostic(code(prax::database_unreachable))]
    Unreachable(String),

    /// The server answered a new connection and refused it (a wrong
    /// password, a missing database, too many connections, ...). Worded
    /// like `MigrationError::ConnectionRefused`.
    #[error("The database refused the connection: {0}")]
    #[diagnostic(code(prax::database_refused))]
    ConnectionRefused(String),

    /// The requested backend's introspection support was not compiled in
    /// (its cargo feature is off). Callers such as `migrate dev` treat this
    /// like an unreachable database (greenfield source) rather than a hard
    /// error, so it is a distinct variant from [`CliError::Config`] to avoid
    /// routing on the human-readable message text.
    #[error("{0}")]
    #[diagnostic(code(prax::feature_unavailable))]
    FeatureUnavailable(String),

    /// Reading the database gave up behind another session's lock on a
    /// table (the introspection session's `lock_timeout`, SQLSTATE 55P03);
    /// the message names the tables. Distinct from [`CliError::Database`]
    /// so a caller with a fallback read (`db pull`) does not wait on the
    /// lock again. Exits with 1 (the general code), as the README
    /// documents: the server answered, so it is no connection error (4).
    #[error("Database error: {0}")]
    #[diagnostic(code(prax::database_locked))]
    Locked(String),

    /// Command error
    #[error("Command error: {0}")]
    #[diagnostic(code(prax::command))]
    Command(String),

    /// Format error
    #[error("Format error: {0}")]
    #[diagnostic(code(prax::format))]
    Format(String),

    /// Code generation error
    #[error("Codegen error: {0}")]
    #[diagnostic(code(prax::codegen))]
    Codegen(String),
}

/// The process exit codes the CLI documents (see the README's "Exit
/// Codes").
pub mod exit_code {
    /// Any error without a more specific code.
    pub const GENERAL: i32 = 1;
    /// A configuration error (prax.toml, `.env`, an unset variable).
    pub const CONFIG: i32 = 2;
    /// The schema does not parse or validate.
    pub const SCHEMA: i32 = 3;
    /// The database could not be reached or refused the connection.
    pub const CONNECTION: i32 = 4;
    /// A migration error (a failed or refused migration, a changed or
    /// missing migration, a database that does not match the schema).
    pub const MIGRATION: i32 = 5;
}

impl CliError {
    /// The exit code the CLI ends with for this error (see [`exit_code`]).
    pub fn exit_code(&self) -> i32 {
        match self {
            CliError::Config(_) => exit_code::CONFIG,
            CliError::Schema(_) | CliError::Validation(_) => exit_code::SCHEMA,
            CliError::Unreachable(_) | CliError::ConnectionRefused(_) => exit_code::CONNECTION,
            CliError::Migration(_) => exit_code::MIGRATION,
            CliError::Io(_)
            | CliError::Database(_)
            | CliError::Locked(_)
            | CliError::FeatureUnavailable(_)
            | CliError::Command(_)
            | CliError::Format(_)
            | CliError::Codegen(_) => exit_code::GENERAL,
        }
    }
}

impl From<toml::de::Error> for CliError {
    fn from(err: toml::de::Error) -> Self {
        CliError::Config(format!("Failed to parse TOML: {}", err))
    }
}

impl From<toml::ser::Error> for CliError {
    fn from(err: toml::ser::Error) -> Self {
        CliError::Config(format!("Failed to serialize TOML: {}", err))
    }
}

impl From<prax_schema::LoadError> for CliError {
    fn from(e: prax_schema::LoadError) -> Self {
        use prax_schema::SchemaError;
        // Resolve SourceId references to file paths for human-readable output.
        let resolved = render_schema_error(&e.error, &e.sources);
        match &e.error {
            SchemaError::ValidationFailed { .. } => CliError::Validation(resolved),
            _ => CliError::Schema(resolved),
        }
    }
}

impl From<prax_schema::SchemaError> for CliError {
    fn from(e: prax_schema::SchemaError) -> Self {
        use prax_schema::SchemaError;
        match &e {
            SchemaError::ValidationFailed { .. } => CliError::Validation(e.to_string()),
            _ => CliError::Schema(e.to_string()),
        }
    }
}

/// Render a SchemaError with file paths resolved from the SourceMap.
fn render_schema_error(err: &prax_schema::SchemaError, sources: &prax_schema::SourceMap) -> String {
    use prax_schema::SchemaError;
    use std::fmt::Write;

    let mut out = err.to_string();
    match err {
        SchemaError::IoError { source, .. } => {
            let _ = write!(out, " ({source})");
        }
        SchemaError::ParseInFile { source, inner } => {
            if let Some(p) = sources.path_of(*source) {
                let _ = write!(out, "\n  in: {}\n  detail: {}", p.display(), inner);
            }
        }
        SchemaError::DuplicateAcrossFiles { first, second, .. }
        | SchemaError::MultipleDatasource { first, second } => {
            if let (Some(a), Some(b)) = (
                sources.path_of(first.source),
                sources.path_of(second.source),
            ) {
                let _ = write!(
                    out,
                    "\n  first:  {} (bytes {}..{})\n  second: {} (bytes {}..{})",
                    a.display(),
                    first.span.start,
                    first.span.end,
                    b.display(),
                    second.span.start,
                    second.span.end,
                );
            }
        }
        SchemaError::ValidationFailed { errors, .. } => {
            for (i, e) in errors.iter().enumerate() {
                let _ = write!(out, "\n  {}. {}", i + 1, render_schema_error(e, sources));
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each error maps to the exit code the README documents.
    #[test]
    fn exit_codes_follow_the_readme_table() {
        let cases = [
            (CliError::Config("x".into()), 2),
            (CliError::Schema("x".into()), 3),
            (CliError::Validation("x".into()), 3),
            (CliError::Unreachable("x".into()), 4),
            (CliError::ConnectionRefused("x".into()), 4),
            (CliError::Migration("x".into()), 5),
            (CliError::Command("x".into()), 1),
            (CliError::Database("x".into()), 1),
            (CliError::Locked("x".into()), 1),
            (CliError::Io(std::io::Error::other("x")), 1),
        ];
        for (err, code) in cases {
            assert_eq!(err.exit_code(), code, "{err:?}");
        }
        // A read that gave up behind another session's lock is no
        // connection error (the server answered): the README says it ends
        // with 1.
        let readme = include_str!("../README.md");
        let general = readme
            .lines()
            .find(|l| l.starts_with("| 1 "))
            .expect("exit code 1 row");
        assert!(general.contains("lock"), "{general}");
    }
}
