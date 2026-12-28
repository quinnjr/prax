//! Shared schema-loading helper used by every CLI command.
//!
//! Resolves the schema path (from --schema, `prax.toml` or default, see
//! [`resolve_schema_path`]), then delegates to `prax_schema::load` which
//! auto-detects file vs. directory.

use std::path::{Path, PathBuf};

use prax_schema::{LoadedSchema, load};

use crate::config::{CONFIG_FILE_NAME, Config, SCHEMA_DIR_PATH, SCHEMA_FILE_PATH};
use crate::error::{CliError, CliResult};

/// The schema path a command reads: `args_path` (`--schema`, a file or a
/// directory) when given; else `[schema] path` in `prax.toml`; else
/// `prax/schema.prax`; else, when that does not exist and `prax/schema/` is a
/// directory, that directory.
///
/// Relative to the current directory, where `prax.toml` is read. With
/// neither default, the file's path is returned, so an error names it.
///
/// # Errors
///
/// `prax.toml` exists and cannot be read.
pub fn resolve_schema_path(args_path: Option<&Path>) -> CliResult<PathBuf> {
    if let Some(path) = args_path {
        return Ok(path.to_path_buf());
    }
    if let Some(path) = configured_path()? {
        return Ok(path);
    }
    Ok(if uses_schema_directory() {
        PathBuf::from(SCHEMA_DIR_PATH)
    } else {
        PathBuf::from(SCHEMA_FILE_PATH)
    })
}

/// `[schema] path` in the current directory's `prax.toml`, if set.
fn configured_path() -> CliResult<Option<PathBuf>> {
    let config = Path::new(CONFIG_FILE_NAME);
    if !config.exists() {
        return Ok(None);
    }
    Ok(Config::load(config)?.schema.path)
}

/// Whether the project's default schema is the directory `prax/schema/`:
/// it exists and `prax/schema.prax` does not.
fn uses_schema_directory() -> bool {
    !Path::new(SCHEMA_FILE_PATH).exists() && Path::new(SCHEMA_DIR_PATH).is_dir()
}

/// The file a command writes a schema to by default: `[schema] path`, else
/// `prax/schema.prax`.
///
/// # Errors
///
/// The project's schema is a directory and `force` is not set: a file beside
/// it would be read in its place, or never read at all. Or `[schema] path`
/// does not exist and does not end in `.prax`, so it may be meant as a
/// directory.
pub fn default_output(force: bool) -> CliResult<PathBuf> {
    let configured = configured_path()?;
    if let Some(path) = &configured
        && !path.exists()
        && !is_prax_file_name(path)
    {
        return Err(CliError::Command(format!(
            "[schema] path in {CONFIG_FILE_NAME}, {}, does not exist and does not end in .prax: \
             name a .prax file, create the directory if it is one, or pass --output <path>. \
             Nothing was written.",
            path.display()
        )));
    }
    let directory = match &configured {
        Some(path) => path.is_dir(),
        None => uses_schema_directory(),
    };
    if directory && (!force || configured.is_some()) {
        let (dir, hint) = match &configured {
            Some(path) => (path.display().to_string(), String::new()),
            None => (
                format!("{SCHEMA_DIR_PATH}/"),
                format!(", or --force to write {SCHEMA_FILE_PATH}, which would be read instead"),
            ),
        };
        return Err(CliError::Command(format!(
            "the project's schema is the directory {dir}. Pass --output <path> to write \
             elsewhere{hint}. Nothing was written."
        )));
    }
    Ok(configured.unwrap_or_else(|| PathBuf::from(SCHEMA_FILE_PATH)))
}

/// The directory a command writes a multi-file schema to by default:
/// `[schema] path`, else `prax/schema/`.
///
/// # Errors
///
/// `[schema] path` is a file (or a `.prax` name), or it is not set and
/// `prax/schema.prax` exists, which would be read in the directory's place.
pub fn default_output_directory() -> CliResult<PathBuf> {
    match configured_path()? {
        Some(path) if path.is_file() || (!path.exists() && is_prax_file_name(&path)) => {
            Err(CliError::Command(format!(
                "[schema] path in {CONFIG_FILE_NAME}, {}, is a file, and this writes a \
                 directory: set it to a directory, or pass --output <directory>. Nothing was \
                 written.",
                path.display()
            )))
        }
        Some(path) => Ok(path),
        None if Path::new(SCHEMA_FILE_PATH).exists() => Err(CliError::Command(format!(
            "{SCHEMA_FILE_PATH} exists and would be read in place of the directory \
             {SCHEMA_DIR_PATH}/. Remove it, set [schema] path in {CONFIG_FILE_NAME} to \
             \"{SCHEMA_DIR_PATH}\", or pass --output <directory>. Nothing was written."
        ))),
        None => Ok(PathBuf::from(SCHEMA_DIR_PATH)),
    }
}

pub(crate) fn is_prax_file_name(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "prax")
}

/// Load the schema from [`resolve_schema_path`].
pub fn load_schema(args_path: Option<&Path>) -> CliResult<LoadedSchema> {
    Ok(load(resolve_schema_path(args_path)?)?)
}
