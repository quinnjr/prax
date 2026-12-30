//! Schema discovery + caching for the read-operation proc-macros.
//!
//! Resolution order (per spec §5):
//! 1. `PRAX_SCHEMA` env var (absolute or relative to `CARGO_MANIFEST_DIR`).
//! 2. Walk up from `CARGO_MANIFEST_DIR` looking for `prax.toml`. Read
//!    `[generator.client].schema`, else what the CLI reads: `[schema].path`,
//!    else `prax/schema.prax`, else, when that does not exist, the directory
//!    `prax/schema/`; each relative to the `prax.toml` location.
//! 3. Hard error otherwise.
//!
//! Any of them may be a directory: every `*.prax` file in it is read and
//! merged, as the CLI does.
//!
//! All errors are emitted as `syn::Error` pinned at
//! `proc_macro2::Span::call_site()` so callers can `to_compile_error()`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use prax_schema::Schema;

/// Per-process cache of parsed schemas, keyed by absolute path.
///
/// Proc-macros expand on a per-call basis; without caching, every
/// invocation would re-parse the schema file (~5-10 ms each). Phase 3's
/// six macros plus the existing `prax_schema!` would dominate compile
/// time on a 50-model crate.
static SCHEMA_CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<Schema>>>> = OnceLock::new();

/// Resolve + parse the schema for the current proc-macro invocation.
///
/// First call per `(path, process)` parses; subsequent calls hit the
/// cache. Returns an `Arc<Schema>` so the caller can hold the schema
/// across the rest of the macro pipeline without re-parsing.
#[allow(dead_code)]
pub fn resolve_schema() -> Result<Arc<Schema>, syn::Error> {
    let path = resolve_schema_path()?;
    let cache = SCHEMA_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    // Poison-tolerant: if a previous parse panicked, drop the poison
    // and continue. Worst case is a re-parse, not a wrong schema.
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&path) {
        return Ok(Arc::clone(existing));
    }
    let failed = |e: &dyn std::fmt::Display| {
        syn::Error::new(
            proc_macro2::Span::call_site(),
            format!("failed to parse schema at {}: {e}", path.display()),
        )
    };
    let schema = if path.is_dir() {
        prax_schema::load(&path)
            .map_err(|e| failed(&name_sources(&e)))?
            .schema
    } else {
        prax_schema::parse_schema_file(&path).map_err(|e| failed(&e))?
    };
    let arc = Arc::new(schema);
    guard.insert(path.clone(), Arc::clone(&arc));
    Ok(arc)
}

/// `error` with the files of the schema directory it is about named, where
/// it numbers them (`source 1`).
fn name_sources(error: &prax_schema::LoadError) -> String {
    let mut message = error.to_string();
    // The highest first: `source 1` starts `source 10`.
    let sources: Vec<_> = error.sources.iter().collect();
    for (id, file) in sources.into_iter().rev() {
        message = message.replace(
            &format!("source {}", id.0),
            &file.path.display().to_string(),
        );
    }
    message
}

/// Emit a hidden constant with an `include_bytes!` of the schema file, or of
/// each file of a schema directory, so rustc's dep graph treats them as
/// inputs to the consuming crate, and of the `prax.toml` that chose it. A
/// file added to the directory is not one until the crate is next compiled.
///
/// The unstable `proc_macro::tracked_path::path` API would be cleaner
/// but isn't on stable yet, so phase 3 uses this `include_bytes!`
/// fallback documented in the spec §5.
#[allow(dead_code)]
pub fn track_schema_dep(path: &Path) -> proc_macro2::TokenStream {
    // A directory that cannot be read has failed in `resolve_schema`.
    let mut files: Vec<PathBuf> = if path.is_dir() {
        prax_schema::loader::discover(path)
            .unwrap_or_default()
            .into_iter()
            .map(|file| file.absolute)
            .collect()
    } else {
        vec![path.to_path_buf()]
    };
    // `PRAX_SCHEMA` is read before any `prax.toml`.
    if std::env::var_os("PRAX_SCHEMA").is_none()
        && let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR")
    {
        files.extend(nearest_prax_toml(Path::new(&manifest_dir)));
    }
    let files = files.iter().map(|file| file.to_string_lossy().into_owned());
    quote::quote! {
        #[doc(hidden)]
        #[allow(dead_code)]
        const _PRAX_SCHEMA_DEP: &[&[u8]] = &[#(include_bytes!(#files)),*];
    }
}

/// The `prax.toml` of `dir` or its nearest ancestor with one.
fn nearest_prax_toml(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|dir| dir.join("prax.toml"))
        .find(|file| file.is_file())
}

/// Resolve the schema path to load for the current proc-macro
/// invocation.
///
/// Used by the cached `resolve_schema` entry point and by tests
/// directly.
pub fn resolve_schema_path() -> Result<PathBuf, syn::Error> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| {
        syn::Error::new(
            proc_macro2::Span::call_site(),
            "CARGO_MANIFEST_DIR is not set; proc-macros must be invoked by Cargo.",
        )
    })?;
    let manifest_dir = PathBuf::from(manifest_dir);

    // 1. `PRAX_SCHEMA` env var wins.
    if let Ok(env_path) = std::env::var("PRAX_SCHEMA") {
        let p = PathBuf::from(&env_path);
        let abs = if p.is_absolute() {
            p
        } else {
            manifest_dir.join(p)
        };
        if !abs.exists() {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                format!(
                    "PRAX_SCHEMA points at '{}' but that file does not exist.",
                    abs.display()
                ),
            ));
        }
        return Ok(abs);
    }

    // 2. Walk up looking for `prax.toml`.
    if let Some(candidate) = nearest_prax_toml(&manifest_dir) {
        let dir = candidate.parent().unwrap_or(&manifest_dir);
        let raw = std::fs::read_to_string(&candidate).map_err(|e| {
            syn::Error::new(
                proc_macro2::Span::call_site(),
                format!("failed to read {}: {e}", candidate.display()),
            )
        })?;
        let toml_val: toml::Value = toml::from_str(&raw).map_err(|e| {
            syn::Error::new(
                proc_macro2::Span::call_site(),
                format!("failed to parse {}: {e}", candidate.display()),
            )
        })?;
        let setting = |table: Option<&toml::Value>, key: &str| {
            table
                .and_then(|t| t.get(key))
                .and_then(|s| s.as_str())
                .map(str::to_string)
        };
        let client = toml_val.get("generator").and_then(|g| g.get("client"));
        let declared = setting(client, "schema")
            .map(|path| ("[generator.client] schema", path))
            .or_else(|| {
                setting(toml_val.get("schema"), "path").map(|path| ("[schema] path", path))
            });
        let Some((name, path)) = declared else {
            let file = dir.join("prax/schema.prax");
            let directory = dir.join("prax/schema");
            if file.exists() {
                return Ok(file);
            }
            if directory.is_dir() {
                return Ok(directory);
            }
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                format!(
                    "prax.toml at {} sets no schema path, and neither '{}' nor the \
                         directory '{}' exists.",
                    candidate.display(),
                    file.display(),
                    directory.display()
                ),
            ));
        };
        let resolved = dir.join(&path);
        if !resolved.exists() {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                format!(
                    "prax.toml at {} declares {name} = '{path}', but '{}' does not exist.",
                    candidate.display(),
                    resolved.display()
                ),
            ));
        }
        return Ok(resolved);
    }

    Err(syn::Error::new(
        proc_macro2::Span::call_site(),
        format!(
            "Could not find a 'prax.toml' in any ancestor of {}. \
             Set PRAX_SCHEMA=path/to/schema.prax or run 'prax init'.",
            manifest_dir.display()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    // The schema_resolve_path tests mutate process-global env vars
    // (`CARGO_MANIFEST_DIR`, `PRAX_SCHEMA`). Hold this lock across an
    // entire test body so concurrent tests in the same suite don't
    // race on env state.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Convenience guard that snapshots and restores the env vars the
    /// resolver touches so tests don't leak state.
    struct EnvGuard {
        manifest: Option<String>,
        schema: Option<String>,
    }

    impl EnvGuard {
        fn new() -> Self {
            let g = Self {
                manifest: std::env::var("CARGO_MANIFEST_DIR").ok(),
                schema: std::env::var("PRAX_SCHEMA").ok(),
            };
            // SAFETY: tests holding `ENV_LOCK` are the only writers.
            unsafe {
                std::env::remove_var("PRAX_SCHEMA");
            }
            g
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: tests holding `ENV_LOCK` are the only writers.
            unsafe {
                match &self.manifest {
                    Some(v) => std::env::set_var("CARGO_MANIFEST_DIR", v),
                    None => std::env::remove_var("CARGO_MANIFEST_DIR"),
                }
                match &self.schema {
                    Some(v) => std::env::set_var("PRAX_SCHEMA", v),
                    None => std::env::remove_var("PRAX_SCHEMA"),
                }
            }
        }
    }

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
    }

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        // Poison-tolerant: a failed test in this suite shouldn't poison
        // the lock and cascade-fail the rest.
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn schema_resolve_prax_schema_absolute_happy_path() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        let abs = tmp.path().join("custom.prax");
        write_file(&abs, "model X { id Int @id @auto }\n");
        // SAFETY: tests hold ENV_LOCK.
        unsafe {
            std::env::set_var("CARGO_MANIFEST_DIR", tmp.path());
            std::env::set_var("PRAX_SCHEMA", &abs);
        }
        let resolved = resolve_schema_path().unwrap();
        assert_eq!(resolved, abs);
    }

    #[test]
    fn schema_resolve_prax_schema_missing_errors() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: tests hold ENV_LOCK.
        unsafe {
            std::env::set_var("CARGO_MANIFEST_DIR", tmp.path());
            std::env::set_var("PRAX_SCHEMA", "/does/not/exist/schema.prax");
        }
        let err = resolve_schema_path().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("PRAX_SCHEMA"));
        assert!(msg.contains("does not exist"));
    }

    #[test]
    fn schema_resolve_walks_up_two_levels() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        // Place prax.toml at root; manifest is two levels deep.
        let manifest = tmp.path().join("apps").join("inner");
        std::fs::create_dir_all(&manifest).unwrap();
        write_file(&tmp.path().join("prax.toml"), "");
        write_file(
            &tmp.path().join("prax/schema.prax"),
            "model X { id Int @id @auto }\n",
        );
        // SAFETY: tests hold ENV_LOCK.
        unsafe {
            std::env::set_var("CARGO_MANIFEST_DIR", &manifest);
        }
        let resolved = resolve_schema_path().unwrap();
        assert_eq!(
            resolved.canonicalize().unwrap(),
            tmp.path().join("prax/schema.prax").canonicalize().unwrap()
        );
    }

    #[test]
    fn schema_resolve_explicit_generator_client_schema_override() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        write_file(
            &tmp.path().join("prax.toml"),
            "[generator.client]\nschema = \"alt.prax\"\n",
        );
        write_file(
            &tmp.path().join("alt.prax"),
            "model X { id Int @id @auto }\n",
        );
        // SAFETY: tests hold ENV_LOCK.
        unsafe {
            std::env::set_var("CARGO_MANIFEST_DIR", tmp.path());
        }
        let resolved = resolve_schema_path().unwrap();
        assert_eq!(
            resolved.canonicalize().unwrap(),
            tmp.path().join("alt.prax").canonicalize().unwrap()
        );
    }

    #[test]
    fn schema_resolve_returns_arc_and_hits_cache_on_second_call() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        let schema = tmp.path().join("custom.prax");
        write_file(&schema, "model X { id Int @id @auto }\n");
        // SAFETY: tests hold ENV_LOCK.
        unsafe {
            std::env::set_var("CARGO_MANIFEST_DIR", tmp.path());
            std::env::set_var("PRAX_SCHEMA", &schema);
        }
        let first = resolve_schema().unwrap();
        let second = resolve_schema().unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "cache should return the same Arc on repeat calls"
        );
    }

    /// `resolve_schema_path` in a project whose `prax.toml` is `config`,
    /// with `files` (each an empty model) under it.
    fn resolve_in(
        config: &str,
        files: &[&str],
    ) -> (tempfile::TempDir, Result<PathBuf, syn::Error>) {
        let tmp = tempfile::tempdir().unwrap();
        write_file(&tmp.path().join("prax.toml"), config);
        for (i, file) in files.iter().enumerate() {
            write_file(
                &tmp.path().join(file),
                &format!("model M{i} {{ id Int @id @auto }}\n"),
            );
        }
        // SAFETY: callers hold ENV_LOCK.
        unsafe {
            std::env::set_var("CARGO_MANIFEST_DIR", tmp.path());
        }
        let resolved = resolve_schema_path();
        (tmp, resolved)
    }

    /// The macros' own setting, then the CLI's order: `[schema] path`,
    /// `prax/schema.prax`, `prax/schema/`.
    #[test]
    fn schema_resolve_follows_the_cli_order() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let all = [
            "own.prax",
            "db/a.prax",
            "prax/schema.prax",
            "prax/schema/b.prax",
        ];
        let both = "[generator.client]\nschema = \"own.prax\"\n[schema]\npath = \"db\"\n";
        for (config, files, expected) in [
            (both, &all[..], "own.prax"),
            ("[schema]\npath = \"db\"\n", &all[..], "db"),
            ("", &all[..], "prax/schema.prax"),
            ("", &all[3..], "prax/schema"),
        ] {
            let (tmp, resolved) = resolve_in(config, files);
            assert_eq!(resolved.unwrap(), tmp.path().join(expected), "{config}");
        }
    }

    /// A configured path that does not exist is an error naming the setting,
    /// not a reason to read the default.
    #[test]
    fn schema_resolve_missing_paths_are_errors() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let (_tmp, resolved) = resolve_in("[schema]\npath = \"db\"\n", &["prax/schema.prax"]);
        let message = resolved.unwrap_err().to_string();
        assert!(message.contains("[schema] path = 'db'"), "{message}");
        let (_tmp, resolved) = resolve_in("", &[]);
        let message = resolved.unwrap_err().to_string();
        assert!(message.contains("prax/schema.prax"), "{message}");
    }

    /// A schema directory is read whole, and each of its files tracked.
    #[test]
    fn schema_resolve_reads_and_tracks_a_directory() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let (_tmp, resolved) = resolve_in("", &["prax/schema/a.prax", "prax/schema/sub/b.prax"]);
        let schema = resolve_schema().unwrap();
        assert!(schema.models.contains_key("M0") && schema.models.contains_key("M1"));
        let tokens = track_schema_dep(&resolved.unwrap()).to_string();
        assert_eq!(tokens.matches("include_bytes").count(), 3, "{tokens}");
        assert!(
            tokens.contains("a.prax") && tokens.contains("b.prax"),
            "{tokens}"
        );
    }

    /// The `prax.toml` that chose the schema is tracked with it, so editing
    /// its `[schema] path` recompiles the crate; one `PRAX_SCHEMA` overrides
    /// is not.
    #[test]
    fn schema_resolve_tracks_prax_toml() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let (tmp, resolved) = resolve_in("", &["prax/schema.prax"]);
        let schema = resolved.unwrap();
        assert!(track_schema_dep(&schema).to_string().contains("prax.toml"));
        // SAFETY: tests hold ENV_LOCK.
        unsafe {
            std::env::set_var("PRAX_SCHEMA", tmp.path().join("prax/schema.prax"));
        }
        assert!(!track_schema_dep(&schema).to_string().contains("prax.toml"));
    }

    /// An error in one file of a schema directory names that file.
    #[test]
    fn schema_resolve_names_the_broken_file_of_a_directory() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let (tmp, _) = resolve_in("", &["prax/schema/a.prax"]);
        write_file(
            &tmp.path().join("prax/schema/sub/b.prax"),
            "model Broken {\n",
        );
        let message = resolve_schema().unwrap_err().to_string();
        assert!(message.contains("sub/b.prax"), "{message}");
    }

    #[test]
    fn track_schema_dep_emits_include_bytes_const() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("schema.prax");
        write_file(&p, "model X { id Int @id @auto }\n");
        let tokens = track_schema_dep(&p);
        let s = tokens.to_string();
        assert!(s.contains("_PRAX_SCHEMA_DEP"));
        assert!(s.contains("include_bytes"));
    }

    #[test]
    fn schema_resolve_no_prax_toml_errors() {
        let _lock = lock();
        let _g = EnvGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: tests hold ENV_LOCK.
        unsafe {
            std::env::set_var("CARGO_MANIFEST_DIR", tmp.path());
        }
        let err = resolve_schema_path().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("prax.toml"));
        assert!(msg.contains("PRAX_SCHEMA"));
    }
}
