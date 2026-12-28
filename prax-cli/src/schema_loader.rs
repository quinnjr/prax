//! Shared schema-loading helper used by every CLI command.
//!
//! Resolves the schema path (from --schema arg or default, see
//! [`resolve_schema_path`]), then delegates to `prax_schema::load` which
//! auto-detects file vs. directory.

use std::path::{Path, PathBuf};

use prax_schema::{LoadedSchema, load};

use crate::config::{SCHEMA_DIR_PATH, SCHEMA_FILE_PATH};
use crate::error::{CliError, CliResult};

/// The schema path a command reads: `args_path` (`--schema`, a file or a
/// directory) when given; else `prax/schema.prax`; else, when that does not
/// exist and `prax/schema/` is a directory, that directory.
///
/// Relative to the current directory, as the default paths are. With
/// neither default, the file's path is returned, so an error names it.
#[must_use]
pub fn resolve_schema_path(args_path: Option<&Path>) -> PathBuf {
    if let Some(path) = args_path {
        return path.to_path_buf();
    }
    if uses_schema_directory() {
        PathBuf::from(SCHEMA_DIR_PATH)
    } else {
        PathBuf::from(SCHEMA_FILE_PATH)
    }
}

/// Whether the project's default schema is the directory `prax/schema/`:
/// it exists and `prax/schema.prax` does not.
fn uses_schema_directory() -> bool {
    !Path::new(SCHEMA_FILE_PATH).exists() && Path::new(SCHEMA_DIR_PATH).is_dir()
}

/// Refuse to create `prax/schema.prax` as a command's default output when
/// the project's schema is the directory `prax/schema/`: the file would be
/// read in its place from then on.
pub fn check_default_output() -> CliResult<()> {
    if uses_schema_directory() {
        return Err(CliError::Command(format!(
            "the project's schema is the directory {SCHEMA_DIR_PATH}/, and {SCHEMA_FILE_PATH} \
             would be read instead of it. Pass --output <path> to write elsewhere, or --force \
             to write {SCHEMA_FILE_PATH} anyway. Nothing was written."
        )));
    }
    Ok(())
}

/// Load the schema from [`resolve_schema_path`].
pub fn load_schema(args_path: Option<&Path>) -> CliResult<LoadedSchema> {
    Ok(load(resolve_schema_path(args_path))?)
}
